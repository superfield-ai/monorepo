//! Step: CodeChangeProposal — propose a validated source change through the
//! Sharp semantic-merge gate (issue #706).
//!
//! This is the step that converts the appliance from a knowledge gardener into
//! a self-improving software project (PRD §1/§5: agents propose *validated code
//! changes* humans approve). Where every other gardening step writes documents
//! (`nexum.page_revisions`) or project-graph nodes (`nexum.project_nodes`), this
//! step:
//!
//! 1. Selects an open Issue/Feature node from the project graph
//!    ([`sf_db::list_nodes`]).
//! 2. Asks the agent executor for a proposed source diff scoped to that node.
//! 3. Runs [`sharp::semantic_merge::semantic_merge_rust`] + `cargo check` as
//!    the validation gate ([`gate_proposal`]). The gate runs in a scratch
//!    directory and never writes the workspace
//!    (`crates/sharp/docs/git-backed-design.md` §7). No database is involved.
//! 4. Hands a compiling candidate on to the Feature's acceptance criteria.
//!    A proposal that fails to compile is refused
//!    ([`sharp::SharpError::MergeRefused`]) and discarded.
//!
//! # Proposal format
//!
//! The agent emits a single target file's full proposed contents, framed by a
//! leading `FILE:` line:
//!
//! ```text
//! FILE: crates/foo/src/lib.rs
//! pub fn improved() -> u32 { 42 }
//! ```
//!
//! [`parse_proposal`] extracts the `(path, content)` pair. The merge then runs
//! `ours = proposed`, `theirs = base`, so the gate validates that the proposed
//! file compiles against the rest of the workspace. A proposal with no `FILE:`
//! line is treated as empty (the step advances the cursor without proposing).
//!
//! # No-store guarantee
//!
//! A merged candidate exists only as the gate's
//! [`sharp::semantic_merge::MergeResult`], returned **after** the compile gate
//! passes. Sharp keeps no Postgres store, so the step records no episode row
//! (`crates/sharp/docs/git-backed-design.md` §14). On
//! [`sharp::SharpError::MergeRefused`] this step logs the diagnostics and
//! swallows that specific error so the loop's cursor still advances. Any other
//! Sharp error propagates as a [`StepError`].
//!
//! # Workspace root
//!
//! The compile gate needs a real Cargo workspace. The root is read from
//! `SF_CODE_CHANGE_WORKSPACE` (falling back to the current directory). The gate
//! tests below build a scratch crate and need `cargo` and `rust-analyzer` on
//! PATH, but no database. The step test that selects a node from the project
//! graph needs `DATABASE_URL`, so it is `#[ignore]`d like the other loop steps.

use crate::agent::{AgentExecutor, AgentRequest};
use crate::steps::{StepError, StepOutcome};
use sharp::semantic_merge::{semantic_merge_rust, FileVersion, MergeOptions, MergeResult};
use sharp::SharpError;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// A parsed code-change proposal: the target path and its full proposed content.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Proposal {
    /// Relative path of the file the agent proposes to change.
    pub path: String,
    /// Full proposed contents of that file.
    pub content: String,
}

/// Parse the agent's proposal output.
///
/// Recognises a leading `FILE:` line (case-insensitive, leading markdown
/// bullet / fence / whitespace tolerated). Everything after that line — minus a
/// trailing fence — is the proposed file content. Returns `None` when no
/// `FILE:` line or an empty/blank path is found.
pub(crate) fn parse_proposal(text: &str) -> Option<Proposal> {
    // Find the FILE: line; capture its path.
    let mut path: Option<String> = None;
    let mut content_lines: Vec<&str> = Vec::new();
    let mut in_body = false;

    for raw in text.lines() {
        if !in_body {
            // Strip a leading markdown fence (``` / ```rust) before the marker.
            let trimmed = raw.trim_start_matches([' ', '\t', '-', '*', '+']).trim();
            if trimmed.starts_with("```") {
                continue;
            }
            if let Some(rest) = strip_prefix_ci(trimmed, "FILE:") {
                let p = rest.trim().trim_matches('`').trim();
                if !p.is_empty() {
                    path = Some(p.to_string());
                    in_body = true;
                }
            }
            continue;
        }

        // In the body: stop at a closing fence.
        if raw.trim() == "```" {
            break;
        }
        content_lines.push(raw);
    }

    let path = path?;
    let mut content = content_lines.join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    Some(Proposal { path, content })
}

/// Case-insensitive prefix strip. Returns the remainder if `s` starts with
/// `prefix` (ignoring ASCII case), else `None`.
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// Resolve the Cargo workspace root for the compile gate.
fn workspace_root() -> PathBuf {
    std::env::var("SF_CODE_CHANGE_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default())
}

/// Build the agent request that asks for a source diff scoped to `node_title`.
fn build_request(node_title: &str) -> AgentRequest {
    let system = "You are a senior Rust engineer improving the Superfield codebase. \
                  Propose the smallest source change that advances the selected work item. \
                  Emit exactly one file's full new contents in this format:\n\
                  FILE: <relative path to a .rs file>\n\
                  <the complete new file contents>\n\
                  Output only the FILE: line and the file body — no prose, no diff markers, \
                  no markdown fences. The change MUST compile.";
    let user = format!(
        "Selected work item: {node_title}\n\n\
         Propose a validated Rust source change for this item."
    );
    AgentRequest {
        system: system.to_string(),
        user,
    }
}

/// Gate one proposal: merge it over the file on disk under `root` with Sharp's
/// Rust semantic merge, then `cargo check` the merged tree in a scratch
/// directory. `ours` carries the proposed change and `theirs` matches the base
/// (no competing edit), so the gate validates that the proposed file compiles
/// against the rest of the workspace. `root` is never written.
///
/// # Errors
///
/// [`SharpError::MergeRefused`] when the merged tree does not compile; other
/// variants for rust-analyzer, cargo or I/O failures.
pub(crate) async fn gate_proposal(
    root: &Path,
    proposal: &Proposal,
) -> Result<MergeResult, SharpError> {
    let base_content = tokio::fs::read_to_string(root.join(&proposal.path))
        .await
        .unwrap_or_default();
    let base = vec![FileVersion {
        path: PathBuf::from(&proposal.path),
        content: base_content,
    }];
    let ours = vec![FileVersion {
        path: PathBuf::from(&proposal.path),
        content: proposal.content.clone(),
    }];
    let options = MergeOptions {
        workspace_root: root.to_path_buf(),
        rust_analyzer_path: None,
        ra_timeout_ms: 60_000,
    };
    semantic_merge_rust(&base, &ours, &base, &options).await
}

/// Run the CodeChangeProposal step.
///
/// Selects an open Issue/Feature node, asks the executor for a proposed source
/// change, and gates it through Sharp's semantic merge + `cargo check`. A
/// compiling candidate goes on to the Feature's acceptance criteria. A
/// non-compiling proposal is refused and discarded (the step still
/// returns `Ok` so the cursor advances). Returns an empty [`StepOutcome`] with
/// no work when there is no open node; otherwise the returned outcome carries
/// the cost the executor reported (issue #712).
pub(super) async fn run(
    pool: &sqlx::PgPool,
    workspace_id: Uuid,
    executor: &dyn AgentExecutor,
) -> Result<StepOutcome, StepError> {
    run_in(pool, workspace_id, executor, workspace_root()).await
}

/// [`run`] against the Cargo workspace at `root`, so a test names its scratch crate without setting
/// `SF_CODE_CHANGE_WORKSPACE`.
async fn run_in(
    pool: &sqlx::PgPool,
    workspace_id: Uuid,
    executor: &dyn AgentExecutor,
    root: PathBuf,
) -> Result<StepOutcome, StepError> {
    // Step 1: select an open Issue/Feature node.
    let Some(node) = select_open_node(pool).await? else {
        // Nothing to propose against — advance cursor, no executor call, no cost.
        return Ok(StepOutcome::default());
    };

    // Step 2: ask the agent for a proposed source diff.
    let resp = executor.run(build_request(&node.content)).await?;
    let outcome = StepOutcome {
        cost_usd: resp.cost_usd,
    };
    let Some(proposal) = parse_proposal(&resp.content) else {
        return Ok(outcome); // no parseable proposal — advance cursor (cost already incurred).
    };

    // Step 3: the semantic-merge + cargo check gate, against the file on disk.
    match gate_proposal(&root, &proposal).await {
        Ok(merged) => {
            tracing::info!(
                "code_change_proposal: proposal for {:?} compiles ({} file(s), {} rename(s))",
                node.content,
                merged.files.len(),
                merged.renames.len()
            );
            // Issue #861 loop wiring: once a code-change proposal for a
            // Feature node compiles and merges, execute that Feature's
            // attached acceptance criteria and record one verdict per
            // criterion. See `crate::acceptance::resolve_attached_criteria`'s
            // doc comment for why this currently no-ops (the assertion-schema
            // migration is sibling issue #860's, not yet shipped) — this call
            // site is the forward-compatible seam for once it lands.
            if node.node_type == "Feature" {
                let change_title = format!("loop: code change for {}", node.content);
                if let Err(e) = crate::acceptance::execute_criteria_for_feature_change(
                    pool,
                    workspace_id,
                    &node,
                    &change_title,
                )
                .await
                {
                    tracing::warn!(
                        feature = %node.content,
                        error = %e,
                        "code_change_proposal: acceptance-criteria execution failed for feature"
                    );
                }
            }
            Ok(outcome)
        }
        // A non-compiling proposal is refused, not stored — advance the cursor.
        Err(SharpError::MergeRefused { diagnostics }) => {
            tracing::info!(
                "code_change_proposal: proposal for {:?} refused (non-compiling), discarded:\n{}",
                node.content,
                diagnostics
            );
            Ok(outcome)
        }
        Err(e) => Err(StepError::Sharp(e)),
    }
}

/// Select the first open Issue or Feature node, preferring Issues.
///
/// Returns `None` when no open node exists.
async fn select_open_node(pool: &sqlx::PgPool) -> Result<Option<sf_db::ProjectNode>, StepError> {
    for node_type in ["Issue", "Feature"] {
        let nodes = sf_db::list_nodes(pool, Some(node_type)).await?;
        if let Some(node) = nodes.into_iter().find(|n| n.state == "open") {
            return Ok(Some(node));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steps::GardeningStep;

    #[test]
    fn step_name() {
        assert_eq!(
            GardeningStep::CodeChangeProposal.name(),
            "code_change_proposal"
        );
    }

    #[test]
    fn parse_basic_proposal() {
        let text = "FILE: crates/foo/src/lib.rs\npub fn f() -> u32 { 1 }";
        let p = parse_proposal(text).expect("must parse");
        assert_eq!(p.path, "crates/foo/src/lib.rs");
        assert_eq!(p.content, "pub fn f() -> u32 { 1 }\n");
    }

    #[test]
    fn parse_tolerates_fences_and_case() {
        let text = "```rust\n- file: `src/main.rs`\nfn main() {}\n```";
        let p = parse_proposal(text).expect("must parse");
        assert_eq!(p.path, "src/main.rs");
        assert_eq!(p.content, "fn main() {}\n");
    }

    #[test]
    fn parse_multiline_body_preserved() {
        let text = "FILE: src/lib.rs\nfn a() {}\n\nfn b() {}";
        let p = parse_proposal(text).expect("must parse");
        assert_eq!(p.content, "fn a() {}\n\nfn b() {}\n");
    }

    #[test]
    fn parse_no_file_line_yields_none() {
        assert!(parse_proposal("just prose, no proposal here").is_none());
    }

    #[test]
    fn parse_blank_path_yields_none() {
        assert!(parse_proposal("FILE:\nfn main() {}").is_none());
    }

    #[test]
    fn build_request_mentions_node_and_format() {
        let req = build_request("Add retry to the loop");
        assert!(req.user.contains("Add retry to the loop"));
        assert!(req.system.contains("FILE:"));
    }

    const SCRATCH_MANIFEST: &str = "[package]\nname = \"scratch\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n[[bin]]\nname = \"scratch\"\npath = \"src/main.rs\"\n";
    const SCRATCH_MAIN: &str = "fn main() {}\n";

    /// A scratch crate whose `src/main.rs` compiles.
    fn scratch_crate() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join("Cargo.toml"), SCRATCH_MANIFEST).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), SCRATCH_MAIN).unwrap();
        dir
    }

    /// The gate passes a compiling proposal and returns the merged file. No
    /// database is involved, and the workspace file is not written.
    #[tokio::test]
    async fn gate_passes_a_compiling_proposal_without_a_database() {
        let root = scratch_crate();
        let proposal =
            parse_proposal("FILE: src/main.rs\nfn main() { let _ = 1 + 1; }").expect("proposal");
        let merged = gate_proposal(root.path(), &proposal)
            .await
            .expect("a compiling proposal passes the gate");
        let file = merged
            .files
            .iter()
            .find(|f| f.path == Path::new("src/main.rs"))
            .expect("the merged file comes back");
        assert_eq!(file.content, proposal.content);
        assert_eq!(
            std::fs::read_to_string(root.path().join("src/main.rs")).unwrap(),
            SCRATCH_MAIN,
            "the gate never writes the workspace"
        );
    }

    /// The gate refuses a non-compiling proposal with `MergeRefused`, and the
    /// workspace file is left as it was.
    #[tokio::test]
    async fn gate_refuses_a_non_compiling_proposal() {
        let root = scratch_crate();
        let proposal =
            parse_proposal("FILE: src/main.rs\nfn main() { let _x: i32 = \"not a number\"; }")
                .expect("proposal");
        match gate_proposal(root.path(), &proposal).await {
            Err(SharpError::MergeRefused { diagnostics }) => {
                assert!(!diagnostics.is_empty(), "the refusal carries diagnostics")
            }
            other => panic!("expected MergeRefused, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(root.path().join("src/main.rs")).unwrap(),
            SCRATCH_MAIN,
            "a refused proposal leaves the workspace as it was"
        );
    }

    /// Integration: the code-change step selects an open node, asks the
    /// `FixtureAgentExecutor` once, and gates the proposal through
    /// `semantic_merge_rust` with no Postgres store behind the gate.
    ///
    /// Acceptance criterion (#706): the code-change step invokes
    /// `semantic_merge_rust` for a selected node.
    ///
    /// Requires DATABASE_URL (the nexum project graph) and cargo on PATH for
    /// the compile gate, hence `#[ignore]`.
    #[tokio::test]
    #[ignore = "integration: requires DATABASE_URL (nexum project graph) and cargo on PATH"]
    async fn code_change_step_gates_the_selected_node() {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .expect("connect");

        // Seed an open Issue node for the step to select.
        let issue_id = sf_db::insert_issue(&pool, "Code change loop integration issue", None)
            .await
            .expect("insert issue");

        // A compiling proposal against a scratch crate.
        let scratch = scratch_crate();

        let executor = crate::agent::FixtureAgentExecutor::new(
            "FILE: src/main.rs\nfn main() { let _ = 1 + 1; }",
            "fixture:code_change_proposal",
        );

        super::run_in(
            &pool,
            uuid::Uuid::new_v4(),
            &executor,
            scratch.path().to_path_buf(),
        )
        .await
        .expect("code_change_proposal must succeed on a compiling proposal");

        // The fixture executor was invoked exactly once for the selected node.
        assert_eq!(executor.call_count(), 1);

        // Cleanup the seeded issue node.
        let issues = sf_db::list_nodes(&pool, Some("Issue")).await.expect("list");
        for n in issues
            .iter()
            .filter(|n| n.content == "Code change loop integration issue" || n.id == issue_id)
        {
            sqlx::query("DELETE FROM nexum.links WHERE src = $1 OR dst = $1")
                .bind(n.block_id)
                .execute(&pool)
                .await
                .ok();
            sqlx::query("DELETE FROM nexum.project_nodes WHERE id = $1")
                .bind(n.id)
                .execute(&pool)
                .await
                .ok();
            sqlx::query("DELETE FROM nexum.blocks WHERE id = $1")
                .bind(n.block_id)
                .execute(&pool)
                .await
                .ok();
        }
    }
}
