//! `h0x-core worktree list|create|remove|merge`: git worktrees of a repository, done by the
//! `h0x-wt` shipped beside this binary. Hidden: the app's Worktree dialog uses the API methods.

use super::*;
use crate::api::{WorktreeCreateParams, WorktreeListParams, WorktreeMergeParams, WorktreeRemoveParams};

#[derive(Subcommand)]
pub(super) enum WorktreeCmd {
    /// The worktrees of a repository with their status, main checkout first.
    List(WorktreeListParams),
    /// Make a worktree for a branch (new from --base, or the existing one).
    Create(WorktreeCreateParams),
    /// Remove a worktree; its branch goes too only when its work is in the default branch.
    Remove(WorktreeRemoveParams),
    /// Merge a worktree's branch into the default branch (squashed), then remove it.
    Merge(WorktreeMergeParams),
}

pub(super) fn worktree(
    action: WorktreeCmd,
    call: impl Fn(&str, Value) -> Result<Value, RpcError>,
) -> Result<Out, RpcError> {
    // Relative folders mean the caller's folder, which the core (maybe elsewhere) cannot know.
    let here = |on: &Option<String>, path: String| {
        if on.is_none() { from_here(Some(path)).unwrap_or_default() } else { path }
    };
    let text = |v: &Value| crate::status::one_line(v.as_str().unwrap_or_default());
    Ok(match action {
        WorktreeCmd::List(mut p) => {
            p.folder = here(&p.on, p.folder);
            let r = call("worktree.list", to(&p))?;
            let rows: Vec<String> = r["worktrees"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|w| {
                    let branch = crate::status::one_line(w["branch"].as_str().unwrap_or("(detached)"));
                    let flag = if w["dirty"] == true { " *" } else { "" };
                    format!("{branch:<24} {}{flag}", text(&w["path"]))
                })
                .collect();
            Out { json: r, human: rows.join("\n") }
        }
        WorktreeCmd::Create(mut p) => {
            p.folder = here(&p.on, p.folder);
            let r = call("worktree.create", to(&p))?;
            let human = text(&r["path"]);
            Out { json: r, human }
        }
        WorktreeCmd::Remove(mut p) => {
            p.path = here(&p.on, p.path);
            // A running core older than this binary would ignore `check` and remove.
            let features = if p.check { call("hello", json!({}))?["features"].clone() } else { Value::Null };
            if p.check && !features.as_array().is_some_and(|f| f.iter().any(|f| f == "worktree_check")) {
                return Err(RpcError::new(
                    "needs_update",
                    "the running h0x-core is older and can't check a removal",
                    "h0x-core server restart",
                ));
            }
            let r = call("worktree.remove", to(&p))?;
            let verb = if p.check { "can be removed:" } else { "removed" };
            let human = format!("{verb} {}", text(&r["path"]));
            Out { json: r, human }
        }
        WorktreeCmd::Merge(mut p) => {
            p.path = here(&p.on, p.path);
            let r = call("worktree.merge", to(&p))?;
            let human = format!("merged into {}", text(&r["target"]));
            Out { json: r, human }
        }
    })
}
