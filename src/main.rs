mod add;
mod adopt;
mod card;
mod claude;
mod clean;
mod cmd;
mod compact;
mod config;
mod drain;
mod gate;
mod git;
mod hook;
mod include;
mod index;
mod mcp;
mod plan;
mod remove;
mod search;
mod share;
mod spare;
mod state;
mod top;
mod wt;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use serde_json::json;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

/// Copy-on-write worktrees and a local merge queue for parallel coding agents. Every command prints JSON.
#[derive(Parser)]
#[command(name = "git-airfield", version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Args)]
struct ForGit {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Make a worktree that shares the disk space of unchanged files with the ones you have.
    /// Takes the options of `git worktree add`, and --include <path> to clone an ignored file or directory.
    /// Without a path it goes next to the main checkout, or where `adopt` put the others.
    #[command(visible_alias = "new")]
    Add(ForGit),
    /// Clone the ignored files that .worktreeinclude lists into a worktree that exists already.
    Include { worktree: PathBuf },
    /// List the worktrees, as `git worktree list`.
    List(ForGit),
    /// Remove a worktree and keep its branch, as `git worktree remove`.
    Remove(ForGit),
    /// Move a worktree, as `git worktree move`.
    Move(ForGit),
    /// Protect a worktree from removal, as `git worktree lock`.
    Lock(ForGit),
    /// End the protection, as `git worktree unlock`.
    Unlock(ForGit),
    /// Forget worktrees whose directory is gone, as `git worktree prune`.
    Prune(ForGit),
    /// Repair the links after a directory was moved by hand, as `git worktree repair`.
    Repair(ForGit),
    /// Put the main checkout and its worktrees side by side: <dir>/main, <dir>/<branch>. Shows the moves first.
    Adopt {
        /// Move only this one.
        worktree: Option<PathBuf>,
        /// Remembered for the next worktrees.
        #[arg(long, value_name = "DIR")]
        worktrees_dir: Option<PathBuf>,
        /// Move them.
        #[arg(long)]
        yes: bool,
    },
    /// Make a worktree share the disk space of files that another checkout has too. Shows how much first.
    Compact {
        #[arg(default_value = ".")]
        worktree: PathBuf,
        /// Replace the files. A file that a program has open stays.
        #[arg(long)]
        yes: bool,
    },
    /// Keep a spare checkout of a branch, which the next worktree takes over at once.
    Warm { branch: String },
    /// Remove the spare checkout and stop preparing it.
    Cool,
    /// Write a starter .runway.toml and install the pre-push and pre-commit hooks.
    Init,
    /// Get a worktree on a new branch for a task. Reuses a free pooled worktree.
    Start {
        task: String,
        /// Stack on this branch instead of the target.
        #[arg(long)]
        from: Option<String>,
        /// Describe the task in status and top when creating the worktree.
        #[arg(long)]
        goal: Option<String>,
    },
    /// Rebase this branch onto its stack parent, or onto the target. Only its own commits move.
    Sync,
    /// Queue the current branch. The queue verifies and lands it in the background.
    Submit {
        /// Prioritize this item within the configured urgent window (unlimited by default).
        #[arg(long)]
        urgent: bool,
        /// Block until it lands (exit 0) or cannot land (exit 1, with the failure card).
        #[arg(long)]
        wait: bool,
    },
    /// Block until an item lands (exit 0) or cannot land (exit 1). Default: the current branch.
    Wait { id: Option<String> },
    /// The queue, failures and next actions. With an id: that item, with its full failure card.
    Status { id: Option<String> },
    /// Take a failed item so no other agent fixes it too. Prints its failure card.
    /// Without an id: the oldest failure nobody holds.
    Claim { id: Option<String> },
    /// Remove an item from the queue or from the failures.
    Cancel { id: String },
    /// Queue a failed item again unchanged: for a flaky gate.
    Retry { id: String },
    /// Start the configured fixer on a failed item now.
    Fix { id: String },
    /// What the queue would run for this branch: changed files, impact targets, gates.
    /// With another branch: also the files and targets the two share.
    Impact { other: Option<String> },
    /// Return a task's worktree to the pool. Refuses to drop unlanded work without --force.
    Release {
        task: String,
        #[arg(long)]
        force: bool,
    },
    /// Stop landing. Queued items stay queued.
    Pause { reason: Option<String> },
    /// Continue after a pause.
    Resume,
    /// Run the queue in the foreground. Submit starts it by itself.
    Drain,
    /// Totals from the event log: landed, failed, gate runs, queue overhead.
    Stats,
    /// Check git version, config, hooks and remote.
    Doctor,
    /// The workflow for an agent, ready for AGENTS.md.
    Guide,
    /// The queue for a person: live, with keys to claim, retry, fix, cancel and pause.
    Top,
    /// Remove the hooks that init installed.
    Uninstall,
    /// Serve the commands as MCP tools on stdin and stdout.
    Mcp,
    #[command(hide = true)]
    Hook {
        name: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

fn main() {
    let code = match run(Cli::parse().command) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{}", json!({ "error": format!("{error:#}") }));
            2
        }
    };
    std::process::exit(code);
}

fn run(command: Cmd) -> Result<i32> {
    match command {
        Cmd::Guide => {
            print!("{}", cmd::GUIDE);
            return Ok(0);
        }
        Cmd::Mcp => {
            mcp::serve()?;
            return Ok(0);
        }
        Cmd::Remove(_) => return remove::command(&std::env::args().skip(1).collect::<Vec<_>>()),
        Cmd::List(_) | Cmd::Move(_) | Cmd::Lock(_) | Cmd::Unlock(_) | Cmd::Prune(_) | Cmd::Repair(_) => {
            return add::pass_to_git(&std::env::args().skip(1).collect::<Vec<_>>());
        }
        Cmd::Hook { ref name, .. } if name.starts_with("worktree-") => return claude::run(name),
        _ => {}
    }
    let needs_no_checkout = matches!(command, Cmd::Add(_) | Cmd::Adopt { .. } | Cmd::Warm { .. } | Cmd::Cool | Cmd::Hook { .. });
    let repo = if needs_no_checkout { git::Repo::discover_bare(Path::new("."))? } else { git::Repo::discover(Path::new("."))? };
    let reports_outcome = matches!(command, Cmd::Wait { .. } | Cmd::Submit { wait: true, .. } | Cmd::Doctor | Cmd::Sync);
    let reply = match command {
        Cmd::Add(ForGit { args }) => match add::add(&repo, &args)? {
            Some(reply) => reply,
            None => return add::pass_to_git(&[&["add".to_string()], &args[..]].concat()),
        },
        Cmd::Include { worktree } => include::include(&repo, &worktree)?,
        Cmd::Adopt { worktree, worktrees_dir, yes } => adopt::adopt(&repo, worktrees_dir.as_deref(), worktree.as_deref(), yes)?,
        Cmd::Compact { worktree, yes } => compact::compact(&repo, &worktree, yes)?,
        Cmd::Warm { branch } => spare::warm(&repo, &branch)?,
        Cmd::Cool => spare::cool(&repo)?,
        Cmd::Init => cmd::init(&repo)?,
        Cmd::Start { task, from, goal } => cmd::start(&repo, &task, from.as_deref(), goal.as_deref())?,
        Cmd::Sync => cmd::sync(&repo)?,
        Cmd::Submit { urgent, wait } => cmd::submit(&repo, urgent, wait)?,
        Cmd::Wait { id } => cmd::wait_for(&repo, id)?,
        Cmd::Status { id } => cmd::status(&repo, id)?,
        Cmd::Claim { id } => cmd::claim(&repo, id.as_deref())?,
        Cmd::Cancel { id } => cmd::cancel(&repo, &id)?,
        Cmd::Retry { id } => cmd::retry(&repo, &id)?,
        Cmd::Fix { id } => cmd::fix(&repo, &id)?,
        Cmd::Impact { other } => cmd::impact(&repo, other.as_deref())?,
        Cmd::Uninstall => cmd::uninstall(&repo)?,
        Cmd::Release { task, force } => cmd::release(&repo, &task, force)?,
        Cmd::Pause { reason } => cmd::pause(&repo, reason)?,
        Cmd::Resume => cmd::resume(&repo)?,
        Cmd::Drain => drain::drain(&repo)?,
        Cmd::Stats => cmd::stats(&repo)?,
        Cmd::Doctor => cmd::doctor(&repo)?,
        Cmd::Hook { name, .. } => return hook::run(&repo, &name),
        Cmd::Top => {
            top::top(&repo)?;
            return Ok(0);
        }
        _ => unreachable!("handled above"),
    };
    if std::io::stdout().is_terminal() {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        println!("{reply}");
    }
    let landed = matches!(reply["state"].as_str(), None | Some("landed" | "synced"));
    Ok(i32::from(reports_outcome && !(landed && reply["ok"] != false)))
}
