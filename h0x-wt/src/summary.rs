//! Shared LLM summary generation for branches.
//!
//! Generates branch summaries using the configured LLM command, with caching
//! in `.git/h0x-wt/cache/summary/{sanitized_branch}/{diff_hash}.json`. The
//! combined diff (branch diff + working tree diff) is hashed with SHA-256
//! and the hex-truncated digest becomes the filename — so a cache hit is
//! just "does the file exist?" rather than parsing JSON to compare a field.
//!
//! Used by `wt list --full` (Summary column).
//!
//! # Layout and invalidation
//!
//! Content-addressed filename: a successful write to `{hash}.json` means that
//! file holds the summary for that exact diff. No TTL, no separate staleness
//! check — see [`h0x_wt::cache`] for the shared torn-write semantics.
//!
//! The hash covers the diff, not the prompt built from it: [`SUMMARY_TEMPLATE`]
//! and [`prepare_diff`]'s filtering both sit downstream of it. Rewording the
//! prompt therefore leaves every finished branch holding the summary the old
//! one produced. Closing that means hashing the rendered prompt rather than the
//! diff; it stays open because the value is display-only and rebuilding it
//! costs a model call per branch.
//!
//! # Prune on write
//!
//! After a successful write, the branch directory is trimmed to one entry
//! via [`cache::sweep_lru`] with a cap of 1 — same mechanism `sha_cache`
//! uses, just at a per-branch directory with a size of one. The newest-mtime
//! file (the one we just wrote) survives; older hashes are dead weight.
//!
//! Best-effort: two concurrent writers for the same branch can briefly
//! leave two entries, and a sweep racing a just-written sibling can delete
//! it. Worst case is one extra LLM call on the next invocation.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use minijinja::Environment;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use h0x_wt::cache;
use h0x_wt::git::Repository;
use h0x_wt::path::sanitize_for_filename;
use h0x_wt::sync::Semaphore;
use h0x_wt::utils::epoch_now;

use crate::llm::{execute_llm_command, prepare_diff};

/// Limits concurrent LLM calls to avoid overwhelming the network / LLM
/// provider. 8 permits balances parallelism with resource usage — LLM calls
/// are I/O-bound (1-5s network waits), so more permits than the CPU-bound
/// `HEAVY_OPS_SEMAPHORE` (4) but still bounded.
static LLM_SEMAPHORE: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(8));

/// Subdirectory of `.git/h0x-wt/cache/` holding cached summaries.
const KIND: &str = "summary";

/// Cached summary stored in `.git/h0x-wt/cache/summary/{branch}/{hash}.json`.
///
/// The diff hash lives in the filename; the branch lives in the directory
/// name. The `branch` field holds the original (un-sanitized) branch name
/// so `list_all` can surface it for display without needing to reverse
/// `sanitize_for_filename`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CachedSummary {
    pub summary: String,
    /// Original branch name (for display in `wt config state get`).
    pub branch: String,
    /// Unix timestamp when the summary was generated. Used for the "Age"
    /// column in `wt config state get`. Mirrors `CachedCiStatus::checked_at`.
    #[serde(default)]
    pub generated_at: u64,
}

/// Combined diff output for a branch (branch diff + working tree diff)
pub(crate) struct CombinedDiff {
    pub diff: String,
    pub stat: String,
}

/// Template for summary generation.
///
/// Uses commit-message format (subject + body) which naturally produces
/// imperative-mood summaries without "This branch..." preamble.
const SUMMARY_TEMPLATE: &str = r#"<task>Write a summary of this branch's changes as a commit message.</task>

<format>
- Subject line under 50 chars, imperative mood ("Add feature" not "Adds feature")
- Blank line, then a body paragraph or bullet list explaining the key changes
- Output only the message — no quotes, code blocks, or labels
</format>

<diffstat>
{{ git_diff_stat }}
</diffstat>

<diff>
{{ git_diff }}
</diff>
"#;

impl CachedSummary {
    /// Root of all summary cache entries: `.git/h0x-wt/cache/summary/`.
    pub(crate) fn cache_root(repo: &Repository) -> PathBuf {
        cache::cache_dir(repo, KIND)
    }

    /// Per-branch directory holding one file per cached diff hash.
    fn branch_dir(repo: &Repository, branch: &str) -> PathBuf {
        Self::cache_root(repo).join(sanitize_for_filename(branch))
    }

    /// Full path for a specific (branch, hash) pair.
    pub(crate) fn cache_file(repo: &Repository, branch: &str, hash: &str) -> PathBuf {
        Self::branch_dir(repo, branch).join(format!("{hash}.json"))
    }

    /// Read the cached summary for a branch at a specific diff hash.
    /// See [`h0x_wt::cache::read_json`] for the miss semantics.
    pub(crate) fn read(repo: &Repository, branch: &str, hash: &str) -> Option<Self> {
        cache::read_json(&Self::cache_file(repo, branch, hash))
    }

    /// Write the summary at `{branch}/{hash}.json` and prune sibling hashes
    /// for the same branch. `hash` is the SHA-256 digest of the combined
    /// diff that produced this summary.
    pub(crate) fn write(&self, repo: &Repository, hash: &str) {
        cache::write_json(&Self::cache_file(repo, &self.branch, hash), self);
        cache::sweep_lru(&Self::branch_dir(repo, &self.branch), 1);
    }

    /// List one cached summary per branch — the freshest by `generated_at`
    /// when multiple entries coexist transiently from concurrent writers.
    /// Returns newest-first with branch-name tiebreak.
    pub(crate) fn list_all(repo: &Repository) -> Vec<Self> {
        let root = Self::cache_root(repo);
        let Ok(branch_dirs) = fs::read_dir(&root) else {
            return Vec::new();
        };

        let mut out: Vec<Self> = branch_dirs
            .filter_map(|e| e.ok())
            .filter_map(|entry| {
                if !entry.file_type().ok()?.is_dir() {
                    return None;
                }
                freshest_entry(&entry.path())
            })
            .collect();
        out.sort_by(|a, b| {
            b.generated_at
                .cmp(&a.generated_at)
                .then_with(|| a.branch.cmp(&b.branch))
        });
        out
    }

    /// Clear all cached summaries, returning the count of `.json` entries removed.
    ///
    /// Summaries are two levels deep (`summary/{branch}/{hash}.json`), so
    /// iterate branch subdirs and delegate per-directory cleanup to
    /// [`cache::clear_json_files`]. Non-directory entries at the root are
    /// skipped. Empty branch dirs get best-effort rmdir so the tree stays
    /// tidy.
    pub(crate) fn clear_all(repo: &Repository) -> anyhow::Result<usize> {
        let root = Self::cache_root(repo);
        let branch_dirs = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => {
                return Err(
                    anyhow::Error::new(e).context(format!("failed to read {}", root.display()))
                );
            }
        };

        let mut cleared = 0;
        for entry in branch_dirs.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let dir = entry.path();
            cleared += cache::clear_json_files(&dir)?;
            let _ = fs::remove_dir(&dir);
        }
        Ok(cleared)
    }
}

/// Load every `.json` cache entry in a branch directory and return the one
/// with the newest `generated_at`. Corrupt entries are skipped.
fn freshest_entry(dir: &Path) -> Option<CachedSummary> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".json")))
        .filter_map(|e| cache::read_json::<CachedSummary>(&e.path()))
        .max_by_key(|s| s.generated_at)
}

/// Hash a string with SHA-256 and return the first 16 hex chars (64 bits).
///
/// 64 bits is more than enough entropy to make collisions astronomically
/// unlikely at realistic cache sizes. We truncate for shorter, friendlier
/// filenames — the full 256-bit digest would produce 64-char filenames
/// with no practical benefit.
///
/// `DefaultHasher` (previously used) is explicitly undocumented as
/// stable across Rust versions, which is unsafe for a value persisted
/// to disk. SHA-256 is deterministic across toolchains and platforms.
pub(crate) fn hash_diff(diff: &str) -> String {
    use std::fmt::Write as _;
    let mut hasher = Sha256::new();
    hasher.update(diff.as_bytes());
    let mut out = String::with_capacity(16);
    for b in hasher.finalize().iter().take(8) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Compute the combined diff for a branch (branch diff + working tree diff).
///
/// The branch diff measures against the upstream-aware comparison base (see
/// [`Repository::branch_diff_spec`]) — the same ref the `wt list` columns use,
/// not the raw local default — so a stale fork default can't describe upstream
/// commits as the branch's own changes; orphan branches contribute their full
/// content rather than nothing. Returns `None` if there's nothing to summarize
/// (default branch with no changes, or no comparison base and no working tree
/// diff).
pub(crate) fn compute_combined_diff(
    branch: &str,
    head: &str,
    worktree_path: Option<&Path>,
    repo: &Repository,
) -> Option<CombinedDiff> {
    let mut diff = String::new();
    let mut stat = String::new();

    // Branch diff vs the comparison base — skipped for the default-branch row
    // itself (the baseline) and when no comparison base resolves.
    let is_default_branch = repo.default_branch().as_deref() == Some(branch);
    if !is_default_branch
        && let Some(spec) = repo.branch_diff_spec(head)
        && let Some(base) = spec.diff_base
    {
        let prepared = repo.prepare_diff(base, head);
        if let Ok(text) = prepared.capture(["--stat"]) {
            stat.push_str(&text);
        }
        if let Ok(text) = prepared.capture(["--patch"]) {
            diff.push_str(&text);
        }
    }

    // Working tree diff: uncommitted changes
    if let Some(wt_path) = worktree_path {
        let prepared = repo.worktree_at(wt_path).prepare_diff("HEAD");
        if let Ok(wt_stat) = prepared.capture(["--stat"])
            && !wt_stat.trim().is_empty()
        {
            stat.push_str(&wt_stat);
        }
        if let Ok(wt_diff) = prepared.capture(["--patch"])
            && !wt_diff.trim().is_empty()
        {
            diff.push_str(&wt_diff);
        }
    }

    if diff.trim().is_empty() {
        return None;
    }

    Some(CombinedDiff { diff, stat })
}

/// Render the summary prompt template
pub(crate) fn render_prompt(diff: &str, stat: &str) -> anyhow::Result<String> {
    let env = Environment::new();
    let tmpl = env.template_from_str(SUMMARY_TEMPLATE)?;
    let rendered = tmpl.render(minijinja::context! {
        git_diff => diff,
        git_diff_stat => stat,
    })?;
    Ok(rendered)
}

/// Core summary generation pipeline: diff → cache check → LLM → cache write.
///
/// Returns `Ok(None)` when there are no changes to summarize (e.g., default branch
/// with clean worktree). Returns `Ok(Some(full_summary))` on success. Errors
/// propagate from template rendering or LLM execution.
///
/// The list summary task calls this and formats an error its own way.
pub(crate) fn generate_summary_core(
    branch: &str,
    head: &str,
    worktree_path: Option<&Path>,
    llm_command: &str,
    repo: &Repository,
) -> anyhow::Result<Option<String>> {
    let Some(combined) = compute_combined_diff(branch, head, worktree_path, repo) else {
        return Ok(None);
    };

    let diff_hash = hash_diff(&combined.diff);

    // Cache hit is "does the file exist?" — no JSON parse needed for the
    // staleness check because the hash lives in the filename.
    if let Some(cached) = CachedSummary::read(repo, branch, &diff_hash) {
        return Ok(Some(cached.summary));
    }

    // Prepare diff (filter large diffs)
    let prepared = prepare_diff(combined.diff, combined.stat);
    let prompt = render_prompt(&prepared.diff, &prepared.stat)?;

    // Acquire the LLM permit only around the actual LLM call. The no-changes
    // and cache-hit fast paths above return without contending — otherwise a
    // clean `main` branch sits behind up to 8 slow summary calls and misses
    // the collect deadline, surfacing as a `·` in the Summary column.
    let _permit = LLM_SEMAPHORE.acquire();
    let summary = execute_llm_command(llm_command, &prompt)?;

    let cached = CachedSummary {
        summary: summary.clone(),
        branch: branch.to_string(),
        generated_at: epoch_now(),
    };
    cached.write(repo, &diff_hash);

    Ok(Some(summary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use h0x_wt::testing::TestRepo;

    #[test]
    fn test_render_prompt_includes_diff_and_stat() {
        let result = render_prompt("diff content here", "stat content here").unwrap();
        insta::assert_snapshot!(result, @r#"
        <task>Write a summary of this branch's changes as a commit message.</task>

        <format>
        - Subject line under 50 chars, imperative mood ("Add feature" not "Adds feature")
        - Blank line, then a body paragraph or bullet list explaining the key changes
        - Output only the message — no quotes, code blocks, or labels
        </format>

        <diffstat>
        stat content here
        </diffstat>

        <diff>
        diff content here
        </diff>
        "#);
    }

    #[test]
    fn test_hash_diff_is_sha256_prefix() {
        // SHA-256("hello world") hex prefix is "b94d27b9934d3e08".
        assert_eq!(hash_diff("hello world"), "b94d27b9934d3e08");
        // Deterministic.
        assert_eq!(hash_diff("hello world"), hash_diff("hello world"));
        // Different inputs → different hashes.
        assert_ne!(hash_diff("hello"), hash_diff("world"));
    }

    /// The summary the LLM (or the cache) gives, for a branch with changes.
    fn summarize(
        branch: &str,
        head: &str,
        worktree_path: Option<&Path>,
        llm_command: &str,
        repo: &Repository,
    ) -> String {
        generate_summary_core(branch, head, worktree_path, llm_command, repo)
            .unwrap()
            .expect("changes to summarize")
    }

    /// Create a minimal temp git repo (for cache-only tests that don't need branches).
    fn temp_repo() -> (TestRepo, Repository) {
        let t = TestRepo::new();
        t.repo
            .run_command(&["commit", "--allow-empty", "-m", "init"])
            .unwrap();
        let repo = Repository::at(t.path()).unwrap();
        (t, repo)
    }

    /// Create a temp repo with main branch, default-branch config, and a real commit.
    fn temp_repo_configured() -> (TestRepo, Repository, String) {
        let t = TestRepo::new();
        t.repo
            .run_command(&["config", "h0x-wt.default-branch", "main"])
            .unwrap();
        fs::write(t.path().join("README.md"), "# Project\n").unwrap();
        t.repo.run_command(&["add", "README.md"]).unwrap();
        t.repo
            .run_command(&["commit", "-m", "initial commit"])
            .unwrap();
        let head = t
            .repo
            .run_command(&["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let repo = Repository::at(t.path()).unwrap();
        (t, repo, head)
    }

    /// Create a temp repo with main + feature branch that has real changes.
    fn temp_repo_with_feature() -> (TestRepo, Repository, String) {
        let (t, repo, _) = temp_repo_configured();

        repo.run_command(&["checkout", "-b", "feature"]).unwrap();
        fs::write(t.path().join("new.txt"), "new content\n").unwrap();
        repo.run_command(&["add", "new.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "add new file"]).unwrap();

        let head = repo
            .run_command(&["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let repo = Repository::at(t.path()).unwrap();
        (t, repo, head)
    }

    #[test]
    fn test_cache_roundtrip_and_prune_on_write() {
        let (_t, repo) = temp_repo();
        let branch = "feature/test-branch";

        // Empty cache → read misses.
        assert!(CachedSummary::read(&repo, branch, "deadbeef").is_none());

        let first = CachedSummary {
            summary: "Add tests\n\nThis adds unit tests for cache.".to_string(),
            branch: branch.to_string(),
            generated_at: 100,
        };
        first.write(&repo, "deadbeef");

        let loaded = CachedSummary::read(&repo, branch, "deadbeef").unwrap();
        assert_eq!(loaded.summary, first.summary);
        assert_eq!(loaded.branch, first.branch);
        assert_eq!(loaded.generated_at, first.generated_at);

        // Different hash for the same branch is a miss (content-addressed).
        assert!(CachedSummary::read(&repo, branch, "cafebabe").is_none());

        // sweep_lru picks the eviction victim by file mtime; on filesystems
        // with coarse mtime resolution, back-to-back writes can share a tick
        // and the order becomes nondeterministic. Match the gap used in
        // test_sweep_lru_trims_oldest_entries.
        std::thread::sleep(std::time::Duration::from_millis(10));

        // Writing a second hash for the same branch prunes the old one.
        let second = CachedSummary {
            summary: "Refactor tests".to_string(),
            branch: branch.to_string(),
            generated_at: 200,
        };
        second.write(&repo, "cafebabe");

        assert!(CachedSummary::read(&repo, branch, "deadbeef").is_none());
        assert_eq!(
            CachedSummary::read(&repo, branch, "cafebabe")
                .unwrap()
                .summary,
            "Refactor tests"
        );

        let dir =
            CachedSummary::cache_root(&repo).join(h0x_wt::path::sanitize_for_filename(branch));
        let remaining: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["cafebabe.json"]);
    }

    #[test]
    fn test_write_handles_unwritable_path() {
        let (_t, repo) = temp_repo();
        // Block cache directory creation by placing a file where the directory should be
        let wt_dir = repo.wt_dir();
        fs::create_dir_all(&wt_dir).unwrap();
        let cache_parent = wt_dir.join("cache");
        fs::write(&cache_parent, "blocker").unwrap();

        let cached = CachedSummary {
            summary: "test".to_string(),
            branch: "main".to_string(),
            generated_at: 0,
        };
        // Should not panic — just logs and returns
        cached.write(&repo, "deadbeef");
        assert!(CachedSummary::read(&repo, "main", "deadbeef").is_none());

        // Cleanup: remove the blocker file so TempDir cleanup works
        fs::remove_file(&cache_parent).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_write_handles_write_failure() {
        use std::os::unix::fs::PermissionsExt;

        let (_t, repo) = temp_repo();
        // Pre-create the branch dir (which write() would otherwise create)
        // and make it read-only so the json write fails.
        let branch_dir = CachedSummary::cache_root(&repo).join("main");
        fs::create_dir_all(&branch_dir).unwrap();
        fs::set_permissions(&branch_dir, fs::Permissions::from_mode(0o444)).unwrap();

        let cached = CachedSummary {
            summary: "test".to_string(),
            branch: "main".to_string(),
            generated_at: 0,
        };
        // Should not panic — just logs and returns
        cached.write(&repo, "deadbeef");
        assert!(CachedSummary::read(&repo, "main", "deadbeef").is_none());

        // Restore permissions so TempDir cleanup works
        fs::set_permissions(&branch_dir, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn test_cache_file_uses_sanitized_branch() {
        let (_t, repo) = temp_repo();
        let path = CachedSummary::cache_file(&repo, "feature/my-branch", "abc123");
        // Branch dir is sanitized.
        let parent = path
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        assert!(parent.starts_with("feature-my-branch-"));
        // Filename is the raw hash.
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), "abc123.json");
    }

    #[test]
    fn test_list_all_returns_freshest_per_branch() {
        let (_t, repo) = temp_repo();

        CachedSummary {
            summary: "a".to_string(),
            branch: "feature-a".to_string(),
            generated_at: 100,
        }
        .write(&repo, "aaaa");
        CachedSummary {
            summary: "b".to_string(),
            branch: "feature-b".to_string(),
            generated_at: 200,
        }
        .write(&repo, "bbbb");

        let entries = CachedSummary::list_all(&repo);
        assert_eq!(entries.len(), 2);
        let mut branches: Vec<_> = entries.iter().map(|e| e.branch.clone()).collect();
        branches.sort();
        assert_eq!(branches, vec!["feature-a", "feature-b"]);
    }

    #[test]
    fn test_clear_all() {
        let (_t, repo) = temp_repo();

        // Empty cache: zero cleared, no error.
        assert_eq!(CachedSummary::clear_all(&repo).unwrap(), 0);

        CachedSummary {
            summary: "a".to_string(),
            branch: "feature-a".to_string(),
            generated_at: 0,
        }
        .write(&repo, "aaaa");
        CachedSummary {
            summary: "b".to_string(),
            branch: "feature-b".to_string(),
            generated_at: 0,
        }
        .write(&repo, "bbbb");

        assert_eq!(CachedSummary::clear_all(&repo).unwrap(), 2);
        assert!(CachedSummary::read(&repo, "feature-a", "aaaa").is_none());
        assert!(CachedSummary::read(&repo, "feature-b", "bbbb").is_none());
    }

    #[test]
    fn test_clear_all_propagates_non_not_found_read_dir_error() {
        let (_t, repo) = temp_repo();

        // Put a regular file where the summaries root is expected so
        // read_dir returns NotADirectory (non-NotFound).
        let root = CachedSummary::cache_root(&repo);
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        fs::write(&root, "not a dir").unwrap();

        let err = CachedSummary::clear_all(&repo).unwrap_err();
        assert!(
            err.to_string().contains("failed to read"),
            "expected read-failure context, got: {err}"
        );
    }

    #[test]
    fn test_clear_all_propagates_per_file_remove_error() {
        let (_t, repo) = temp_repo();

        // Real entry to make the branch dir exist.
        CachedSummary {
            summary: "a".to_string(),
            branch: "feature".to_string(),
            generated_at: 0,
        }
        .write(&repo, "aaaa");

        // Replace the json file with a directory named `bad.json` so
        // remove_file returns a non-NotFound error (EISDIR / similar).
        let branch_dir = CachedSummary::cache_root(&repo).join("feature");
        for entry in fs::read_dir(&branch_dir).unwrap().flatten() {
            fs::remove_file(entry.path()).unwrap();
        }
        fs::create_dir(branch_dir.join("bad.json")).unwrap();

        let err = CachedSummary::clear_all(&repo).unwrap_err();
        assert!(
            err.to_string().contains("failed to remove"),
            "expected remove-failure context, got: {err}"
        );
    }

    #[test]
    fn test_clear_all_skips_non_json_and_non_dir_entries() {
        let (_t, repo) = temp_repo();

        let root = CachedSummary::cache_root(&repo);
        fs::create_dir_all(&root).unwrap();
        // Real branch dir with one entry that should be counted.
        let branch_dir = root.join("feature");
        fs::create_dir_all(&branch_dir).unwrap();
        fs::write(branch_dir.join("aaaa.json"), "{}").unwrap();
        // Non-.json siblings inside the branch dir must be skipped.
        fs::write(branch_dir.join("README"), "stray").unwrap();
        // Stray file at the root (not a branch dir) must be skipped.
        fs::write(root.join("stray.txt"), "noise").unwrap();

        let count = CachedSummary::clear_all(&repo).unwrap();
        assert_eq!(count, 1, "only the .json inside a branch dir should count");
        assert!(!branch_dir.join("aaaa.json").exists());
        assert!(branch_dir.join("README").exists());
        assert!(root.join("stray.txt").exists());
    }

    #[test]
    fn test_compute_combined_diff_with_branch_changes() {
        let (t, repo, head) = temp_repo_with_feature();

        let result = compute_combined_diff("feature", &head, Some(t.path()), &repo);
        assert!(result.is_some());
        let combined = result.unwrap();
        assert!(combined.diff.contains("new.txt"));
        assert!(combined.stat.contains("new.txt"));
    }

    #[test]
    fn test_compute_combined_diff_default_branch_no_changes() {
        let (t, repo, head) = temp_repo_configured();

        let result = compute_combined_diff("main", &head, Some(t.path()), &repo);
        assert!(result.is_none());
    }

    #[test]
    fn test_compute_combined_diff_with_uncommitted_changes() {
        let (t, repo, head) = temp_repo_with_feature();
        // Add uncommitted changes
        fs::write(t.path().join("uncommitted.txt"), "wip\n").unwrap();
        repo.run_command(&["add", "uncommitted.txt"]).unwrap();

        let result = compute_combined_diff("feature", &head, Some(t.path()), &repo);
        assert!(result.is_some());
        let combined = result.unwrap();
        // Should contain both the branch diff and the working tree diff
        assert!(combined.diff.contains("new.txt"));
        assert!(combined.diff.contains("uncommitted.txt"));
    }

    #[test]
    fn test_compute_combined_diff_branch_only_no_worktree() {
        let (_t, repo, head) = temp_repo_with_feature();
        // Branch-only item (no worktree data) — only branch diff included
        let result = compute_combined_diff("feature", &head, None, &repo);
        assert!(result.is_some());
        let combined = result.unwrap();
        assert!(combined.diff.contains("new.txt"));
    }

    #[test]
    fn test_compute_combined_diff_no_default_branch_with_worktree_changes() {
        // Repo without default-branch config and exotic branch names that
        // infer_default_branch_locally() won't detect (it checks "main",
        // "master", "develop", "trunk"). This ensures default_branch() returns
        // None, exercising the code path where branch diff is skipped.
        let t = TestRepo::new();
        t.commit("initial commit");
        // Rename to exotic branch name so infer_default_branch_locally() returns None
        t.run_git(&["branch", "-m", "main", "init-branch"]);
        t.run_git(&["checkout", "-b", "feature"]);
        t.run_git(&["commit", "--allow-empty", "-m", "feature commit"]);

        // Add uncommitted changes
        fs::write(t.path().join("wip.txt"), "work in progress\n").unwrap();
        t.repo.run_command(&["add", "wip.txt"]).unwrap();

        let head = t
            .repo
            .run_command(&["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let repo = Repository::at(t.path()).unwrap();

        // Verify default_branch() actually returns None with these branch names
        assert!(
            repo.default_branch().is_none(),
            "expected no default branch with exotic branch names"
        );

        let result = compute_combined_diff("feature", &head, Some(t.path()), &repo);
        assert!(
            result.is_some(),
            "should include working tree diff even without default branch"
        );
        let combined = result.unwrap();
        assert!(combined.diff.contains("wip.txt"));
    }

    #[test]
    fn test_compute_combined_diff_orphan_branch_shows_full_content() {
        // An orphan branch shares no history with the default, so a three-dot
        // diff has no merge base — the branch diff must fall back to the
        // orphan's full content (vs the empty tree) instead of summarizing
        // nothing.
        let (t, _repo, _) = temp_repo_configured();
        t.run_git(&["checkout", "--orphan", "orphan-feature"]);
        t.run_git(&["rm", "-rf", "."]);
        fs::write(t.path().join("orphan.txt"), "orphan content\n").unwrap();
        t.repo.run_command(&["add", "orphan.txt"]).unwrap();
        t.repo
            .run_command(&["commit", "-m", "orphan root"])
            .unwrap();
        let head = t
            .repo
            .run_command(&["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let repo = Repository::at(t.path()).unwrap();

        let result = compute_combined_diff("orphan-feature", &head, Some(t.path()), &repo);
        let combined = result.expect("orphan branch with content must summarize");
        assert!(
            combined.diff.contains("orphan.txt"),
            "diff: {}",
            combined.diff
        );
        assert!(
            combined.stat.contains("orphan.txt"),
            "stat: {}",
            combined.stat
        );
    }

    #[test]
    fn test_compute_combined_diff_uses_upstream_aware_base() {
        // When the local default branch lags its upstream, the summary must
        // diff against the upstream tip (the comparison base), not the stale
        // local default — otherwise it describes upstream commits as this
        // branch's own changes.
        let (t, _repo, _) = temp_repo_configured(); // main at C1
        // A local "upstream" branch one commit ahead of main, with main's
        // tracking ref pointed at it so local main lags by that commit.
        t.run_git(&["branch", "origin-main"]);
        t.run_git(&["checkout", "origin-main"]);
        fs::write(t.path().join("upstream.txt"), "from upstream\n").unwrap();
        t.repo.run_command(&["add", "upstream.txt"]).unwrap();
        t.repo
            .run_command(&["commit", "-m", "upstream commit"])
            .unwrap(); // C2
        // feature branches off the upstream tip (C2) and adds its own commit.
        t.run_git(&["checkout", "-b", "feature"]);
        fs::write(t.path().join("feature.txt"), "feature work\n").unwrap();
        t.repo.run_command(&["add", "feature.txt"]).unwrap();
        t.repo
            .run_command(&["commit", "-m", "feature commit"])
            .unwrap();
        // main stays at C1 but tracks origin-main (now C2) → main lags upstream.
        t.run_git(&["branch", "--set-upstream-to=origin-main", "main"]);
        let head = t
            .repo
            .run_command(&["rev-parse", "feature"])
            .unwrap()
            .trim()
            .to_string();
        let repo = Repository::at(t.path()).unwrap();

        let combined = compute_combined_diff("feature", &head, Some(t.path()), &repo)
            .expect("feature has changes to summarize");
        assert!(
            combined.diff.contains("feature.txt"),
            "diff: {}",
            combined.diff
        );
        assert!(
            !combined.diff.contains("upstream.txt"),
            "must diff vs the upstream-aware base, not the stale local default; diff: {}",
            combined.diff
        );
    }

    #[test]
    fn test_generate_summary_calls_llm() {
        let (t, repo, head) = temp_repo_with_feature();

        let summary = summarize(
            "feature",
            &head,
            Some(t.path()),
            "cat >/dev/null && echo 'Add new file'",
            &repo,
        );
        assert_eq!(summary, "Add new file");
    }

    /// The branch summary's diff goes into the prompt, so the user's diff
    /// display settings must not change what the LLM receives. The prompt is
    /// read from the command's stdin: it never reaches a terminal, so nothing
    /// downstream would strip an escape byte that leaked into it.
    #[test]
    fn test_generate_summary_prompt_ignores_diff_display_config() {
        use h0x_wt::path::PathExt as _;

        let (t, repo, head) = temp_repo_with_feature();
        let capture = t.path().join(".git").join("summary-prompt");
        let capture_arg = capture.to_slash_lossy();
        assert!(
            !capture_arg.contains('\''),
            "capture path must not contain single quotes: {capture_arg}"
        );
        let command = format!("cat > '{capture_arg}'; echo 'Add new file'");

        let prompt = || {
            CachedSummary::clear_all(&repo).unwrap();
            let summary = summarize("feature", &head, Some(t.path()), &command, &repo);
            assert_eq!(summary, "Add new file");
            fs::read(&capture).unwrap()
        };

        let default_prompt = prompt();
        assert!(
            !default_prompt.is_empty(),
            "the summary command must have received a prompt to compare"
        );

        for (key, value) in [
            ("color.ui", "always"),
            ("diff.external", "echo"),
            ("diff.noprefix", "true"),
        ] {
            repo.run_command(&["config", key, value]).unwrap();
        }

        let configured_prompt = prompt();
        assert!(
            !configured_prompt.contains(&0x1b),
            "under `color.ui = always` the summary prompt must carry no escape bytes"
        );
        assert_eq!(configured_prompt, default_prompt);
    }

    #[test]
    fn test_generate_summary_caches_result() {
        let (t, repo, head) = temp_repo_with_feature();

        let summary1 = summarize(
            "feature",
            &head,
            Some(t.path()),
            "cat >/dev/null && echo 'Add new file'",
            &repo,
        );
        assert_eq!(summary1, "Add new file");

        // Second call with different command should return cached value
        let summary2 = summarize(
            "feature",
            &head,
            Some(t.path()),
            "cat >/dev/null && echo 'Different output'",
            &repo,
        );
        assert_eq!(summary2, "Add new file");
    }

    #[test]
    fn test_generate_summary_no_changes() {
        let (t, repo, head) = temp_repo_configured();

        let summary = generate_summary_core(
            "main",
            &head,
            Some(t.path()),
            "echo 'should not run'",
            &repo,
        );
        assert_eq!(summary.unwrap(), None);
    }

    #[test]
    fn test_generate_summary_llm_error() {
        let (t, repo, head) = temp_repo_with_feature();

        let summary = generate_summary_core(
            "feature",
            &head,
            Some(t.path()),
            "cat >/dev/null && echo 'fail' >&2 && exit 1",
            &repo,
        );
        assert!(summary.is_err());
        // A failure is not cached: the next run asks again.
        assert!(CachedSummary::list_all(&repo).is_empty());
    }
}
