use crate::cmd;
use crate::git::Repo;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::Path;

/// MCP over stdio: one JSON-RPC message per line.
pub fn serve() -> Result<()> {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Err(error) => json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": error.to_string() } }),
            Ok(request) => {
                // No id: a notification, which gets no reply.
                let Some(id) = request.get("id").cloned() else { continue };
                let method = request["method"].as_str().unwrap_or_default();
                match handle(method, &request["params"]) {
                    Some(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    None => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {method}") } }),
                }
            }
        };
        writeln!(out, "{reply}")?;
        out.flush()?;
    }
    Ok(())
}

fn handle(method: &str, params: &Value) -> Option<Value> {
    match method {
        "initialize" => Some(json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2024-11-05"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "git-airfield", "version": env!("CARGO_PKG_VERSION") },
            "instructions": cmd::GUIDE,
        })),
        "ping" => Some(json!({})),
        "tools/list" => Some(json!({ "tools": tools() })),
        "tools/call" => {
            let outcome = call(params["name"].as_str().unwrap_or_default(), &params["arguments"]);
            let failed = outcome.is_err();
            let body = outcome.unwrap_or_else(|error| json!({ "error": format!("{error:#}") }));
            Some(json!({ "content": [{ "type": "text", "text": body.to_string() }], "isError": failed }))
        }
        _ => None,
    }
}

fn call(name: &str, args: &Value) -> Result<Value> {
    let repo = Repo::discover(Path::new(args["cwd"].as_str().unwrap_or(".")))?;
    let text = |key: &str| args[key].as_str().map(String::from);
    let need = |key: &str| text(key).with_context(|| format!("missing argument {key}"));
    let flag = |key: &str, default: bool| args[key].as_bool().unwrap_or(default);
    match name {
        "runway_status" => cmd::status(&repo, text("id")),
        "runway_start" => cmd::start(&repo, &need("task")?, text("from").as_deref(), text("goal").as_deref()),
        "runway_sync" => cmd::sync(&repo),
        "runway_submit" => cmd::submit(&repo, flag("urgent", false), flag("wait", true)),
        "runway_wait" => cmd::wait_for(&repo, text("id")),
        "runway_claim" => cmd::claim(&repo, text("id").as_deref()),
        "runway_cancel" => cmd::cancel(&repo, &need("id")?),
        "runway_retry" => cmd::retry(&repo, &need("id")?),
        "runway_impact" => cmd::impact(&repo, text("other").as_deref()),
        "runway_release" => cmd::release(&repo, &need("task")?, flag("force", false)),
        _ => bail!("unknown tool {name}"),
    }
}

fn tools() -> Vec<Value> {
    let cwd = json!({ "type": "string", "description": "Your worktree path. Default: the server's directory." });
    let id = json!({ "type": "string", "description": "Item id: the branch name." });
    let task = json!({ "type": "string", "description": "Task name, used as the branch name." });
    let flag = |description: &str| json!({ "type": "boolean", "description": description });
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": { "type": "object", "properties": properties, "required": required },
        })
    };
    vec![
        tool(
            "runway_start",
            "Get a worktree on a new branch for a task. Do all edits and commits there.",
            json!({
                "task": task, "cwd": cwd,
                "goal": { "type": "string", "description": "Task goal shown in status and top on creation." },
                "from": { "type": "string", "description": "Stack on this branch instead of the target." } }),
            &["task"],
        ),
        tool(
            "runway_sync",
            "Rebase the branch in cwd onto its stack parent, or onto the target. Use after a conflict card.",
            json!({ "cwd": cwd }),
            &["cwd"],
        ),
        tool(
            "runway_submit",
            "Queue the branch checked out in cwd and wait for the verdict: landed, or failed with a failure card.",
            json!({ "cwd": cwd, "urgent": flag("Prioritize this item within the configured urgent window (unlimited by default)."), "wait": flag("Default true. False returns at once.") }),
            &["cwd"],
        ),
        tool(
            "runway_wait",
            "Wait for a queued item's verdict. Use after a submit that did not wait.",
            json!({ "id": id, "cwd": cwd }),
            &[],
        ),
        tool(
            "runway_status",
            "The queue, failures and next actions. With id: that item with its full failure card.",
            json!({ "id": id, "cwd": cwd }),
            &[],
        ),
        tool(
            "runway_claim",
            "Take a failed item before fixing it, so no other agent fixes it too. Returns its failure card. Without id: the oldest failure nobody holds.",
            json!({ "id": id, "cwd": cwd }),
            &[],
        ),
        tool("runway_cancel", "Remove an item from the queue or the failures.", json!({ "id": id, "cwd": cwd }), &["id"]),
        tool(
            "runway_retry",
            "Queue a failed item again with the same commits. Only when its card shows a failure the item did not cause.",
            json!({ "id": id, "cwd": cwd }),
            &["id"],
        ),
        tool(
            "runway_impact",
            "What the queue would run for the branch in cwd: changed files, impact targets, and which gates run. With other: what the two branches share.",
            json!({ "cwd": cwd, "other": { "type": "string", "description": "Another branch to compare with." } }),
            &["cwd"],
        ),
        tool(
            "runway_release",
            "Return a task's worktree to the pool. Refuses to drop unlanded work unless force is true.",
            json!({ "task": task, "cwd": cwd, "force": flag("Discard unlanded work.") }),
            &["task"],
        ),
    ]
}
