mod card;
mod cmd;
mod config;
mod drain;
mod gate;
mod git;
mod hook;
mod mcp;
mod plan;
mod search;
mod state;
mod top;
mod wt;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::json;
use std::io::IsTerminal;
use std::path::Path;

/// Local merge queue for parallel coding agents. Every command prints JSON.
#[derive(Parser)]
#[command(name = "git-airfield", version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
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
        _ => {}
    }
    let repo = git::Repo::discover(Path::new("."))?;
    let reports_outcome = matches!(command, Cmd::Wait { .. } | Cmd::Submit { wait: true, .. } | Cmd::Doctor | Cmd::Sync);
    let reply = match command {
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
        Cmd::Guide | Cmd::Mcp => unreachable!("handled above"),
    };
    if std::io::stdout().is_terminal() {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        println!("{reply}");
    }
    let landed = matches!(reply["state"].as_str(), None | Some("landed" | "synced"));
    Ok(i32::from(reports_outcome && !(landed && reply["ok"] != false)))
}
