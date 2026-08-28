use clap::{Parser, Subcommand};
use forge_core::exit::{CommandOutcome, EXIT_NOT_APPLICABLE, EXIT_REFUSED};
use forge_core::plan::schema;
use forge_core::{
    claim_state, dominant_skip_cause, ClaimState, CompletionRule, Database, ExplainedSkip, Feature,
    FeatureKind, FeatureStatus, GateVerdict, Group, GroupChild, ParallelGroup, SCHEMA_VERSION,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

// --- CLI ---

#[derive(Parser)]
#[command(name = "forgectl")]
#[command(about = "Local forge for engineering project coordination")]
#[command(version = forge_core::version_static(env!("CARGO_PKG_VERSION")))]
struct Cli {
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    /// Trunk branch for this invocation, overriding `.forgectl.yaml`.
    ///
    /// The flag layer of the `trunk` configuration key — the top of the
    /// precedence chain in [`forge_core::config`]. Global, like `--db`, and for
    /// the same reason: the branch every worktree, merge and sync is measured
    /// against is not a property of one subcommand.
    #[arg(long, global = true)]
    trunk: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

/// Resolve the plan store to use for this invocation.
///
/// `--db` still names the store; the store is now a directory — the plan
/// checkout, a sibling of the code repo's root named `<stem>.plan`. An
/// explicit `--db` always wins.
///
/// The resolution itself lives in `forge_core::plan::resolve_plan_path` so
/// that `forgectl` and `workctl` cannot disagree about which ledger they are
/// editing. It performs the same git-common-dir walk that used to live here,
/// bare-repo anchor branch and all: `forgectl ensure-worktree` checks features out
/// into linked git worktrees whose cwd holds no store of its own, and
/// resolving a bare relative default there used to load as an empty database
/// and let the next mutating command silently fork a second, disconnected
/// plan. Going through git's common dir finds the main checkout root from any
/// worktree, so every worktree shares the one real store.
///
/// What changed with the configuration split is only where the explicit path
/// comes from: `--db` and `$FORGECTL_DB` are the flag and environment layers
/// of the `plan_path` key, and `.forgectl.yaml` can name it too, so this asks
/// the resolved configuration rather than reading the flag itself. The derived
/// sibling remains the answer when no layer has one.
///
/// The shared function moved down one step with the key: it is
/// `config::plan_store_path`, which `workctl` calls too, rather than
/// `plan::resolve_plan_path`, which knows nothing about the configuration
/// layers and would therefore have `workctl` deriving a sibling store in a
/// repository whose project file names another one.
fn resolve_db_path(config: &forge_core::config::Config) -> PathBuf {
    forge_core::config::plan_store_path(config)
}

/// Current unix time for claim stamps and lease checks. `dag`/`db` stay pure
/// and take this as a plain `u64` rather than calling `SystemTime::now()`
/// themselves — this is the one place in the CLI layer that does.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The identity a command acts under, given whatever `run` resolved.
///
/// `run` resolves one for every real invocation — `caller_identity`, whose
/// `id` it hands on as `Some(..)` to `execute_command` and `run_shell` alike —
/// so nothing that reaches a terminal arrives here with `None`. The `None` arm
/// is for the unit tests below, which call `execute_command` directly; it is
/// here so that they cannot each answer "no identity" differently from the way
/// the binary does.
///
/// What an absent identity resolves to is this process's own generated name and
/// never a shared literal, which is §7's point: the old `unidentified` fallback
/// made every anonymous caller one caller, so a second session was handed the
/// feature the first had claimed and the lease check was defeated without
/// anybody having done anything wrong. A per-process name cannot collide with
/// another process's.
fn caller_of(agent: Option<&str>) -> &str {
    match agent {
        Some(id) => id,
        None => forge_core::node::process_generated_name(),
    }
}

/// Record `caller` as holding `feature_id`, refreshing the lease. Advances
/// status to `in-progress` only if the feature hasn't started yet —
/// reclaiming an already-`coded`-or-further feature to resume it must not
/// regress it back to square one.
/// Returns the claim it displaced, when that was somebody else's — so the
/// caller can say so. An agent that silently inherits an expired claim has no
/// way to know it is resuming part-finished work rather than starting clean,
/// and `claim_feature` deliberately does not reset the status it finds, so
/// that half-done state is exactly what it gets.
fn claim_feature(
    db: &mut Database,
    feature_id: &str,
    caller: &str,
    now: u64,
) -> Option<ClaimState> {
    let mut displaced = None;
    if let Some(f) = db.get_feature_mut(feature_id) {
        let prior = claim_state(f, now);
        if prior.holder().is_some_and(|by| by != caller) {
            displaced = Some(prior);
        }
        f.claimed_by = Some(caller.to_string());
        f.claimed_at = Some(now);
        if matches!(f.status, FeatureStatus::Proposed | FeatureStatus::Specced) {
            f.status = FeatureStatus::InProgress;
        }
    }
    displaced
}

/// What `select-next --claim`, `select-batch --claim` and `claim` print on
/// taking a feature, including the takeover note when one is owed.
fn print_claim_taken(id: &str, caller: &str, displaced: Option<ClaimState>) {
    println!("Claimed {} for {}", id, caller);
    match displaced {
        Some(ClaimState::Expired { by, secs_ago }) => println!(
            "  Took over an expired claim from {} (lease ran out {} ago) \u{2014} this work may be part-finished; read its branch and status before starting.",
            by,
            human_duration(secs_ago)
        ),
        Some(ClaimState::Released { by }) => {
            println!("  Reclaimed from {}, whose claim was already released.", by)
        }
        _ => {}
    }
}

/// What both refusals say about the claim standing in the caller's way: who
/// holds it, and whether waiting for it is realistic.
///
/// One function rather than a copy in each arm, for the reason `claim_line`
/// was extracted for — two copies of the same sentence are two sentences that
/// will eventually disagree about the same feature. The lease left is read off
/// the state rather than defaulted, so there is no arm in which this prints a
/// duration it has not actually computed: `0s left` and `4h left` call for
/// opposite decisions from the operator reading them.
/// True when an agent id's name half is a generated nonce rather than
/// something a person or config chose — the `anon-` prefix
/// `node::caller_identity` mints for a caller that named itself nothing.
/// Checked on the name half only, via `rsplit` on the separator, so it reads
/// both the keyed form (`<node-id>/anon-…`) and the no-key form (`anon-…`)
/// the same way; grepped from `node::GENERATED_NAME_PREFIX` rather than
/// spelled out here a second time.
fn is_generated_name(id: &str) -> bool {
    id.rsplit(forge_core::node::AGENT_ID_SEPARATOR)
        .next()
        .is_some_and(|name| name.starts_with(forge_core::node::GENERATED_NAME_PREFIX))
}

fn print_live_claim(id: &str, state: &ClaimState) {
    if let (ClaimState::Held { by, secs_held }, Some(left)) = (state, state.secs_remaining()) {
        println!(
            "{} is claimed by {} ({} ago) \u{2014} {} of the lease still to run.",
            id,
            by,
            human_duration(*secs_held),
            human_duration(left)
        );
    }
}

/// A problem statement as it should be stored, or the reason it must not be.
///
/// Every route by which a problem statement reaches a feature goes through
/// here, because the rule is a property of the store rather than of one
/// command: a blank problem is worse than a false one, since nothing
/// downstream can tell an emptied statement apart from work nobody has
/// specified yet. Leaving that rule to `set-problem` alone would let
/// `add-feature ""` create the state `set-problem` refuses to create, and
/// `capture -m ""` blank one that already reads true.
///
/// The text is trimmed on the way in as well as tested, so a statement pasted
/// out of an editor is not stored wrapped in the whitespace that came with it.
fn clean_problem(text: &str) -> Result<String, &'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Problem must not be empty");
    }
    Ok(trimmed.to_string())
}

/// The clap parser for a `FeatureKind` argument.
///
/// clap cannot see the valid kinds through `FromStr`, so `--kind bug` used to
/// be rejected without ever naming `feature`, `dev-scout` or `chore` — neither
/// in the error nor in `--help`. Handing clap the possible values makes it
/// print them in both places, and taking them from `FeatureKind::ALL` means
/// the advertised list is the parsed list rather than a copy of it that a new
/// kind could leave behind.
fn kind_value_parser() -> impl clap::builder::TypedValueParser<Value = FeatureKind> {
    // Imported here rather than at the top of the file: `map` is the only
    // thing this needs from the trait, and nothing else in the module wants it.
    use clap::builder::TypedValueParser as _;
    clap::builder::PossibleValuesParser::new(FeatureKind::ALL.map(|kind| kind.as_str())).map(|s| {
        // Infallible by construction: clap only hands back one of the strings
        // it was given, and those come from the same array `from_str` searches.
        s.parse::<FeatureKind>()
            .expect("clap yields only the possible values, all of which parse")
    })
}

#[derive(Subcommand, Debug)]
enum Commands {
    // --- Feature commands ---
    AddFeature {
        id: String,
        #[arg(allow_hyphen_values = true)]
        problem: String,
        #[arg(allow_hyphen_values = true)]
        branch_name: String,
        #[arg(long, default_value = "proposed")]
        status: FeatureStatus,
        #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
        acceptance_criteria: Vec<String>,
        #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
        test_plan: Vec<String>,
        #[arg(long, default_value = "", allow_hyphen_values = true)]
        agent_handoff: String,
        #[arg(long, default_value = "feature", value_parser = kind_value_parser())]
        kind: FeatureKind,
        #[arg(long, default_value = "5")]
        risk: u8,
        #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
        touchpoints: Vec<String>,
        #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
        test_surfaces: Vec<String>,
    },
    SetStatus {
        id: String,
        status: FeatureStatus,
    },
    /// Take a wontfix feature back out of the archive and into the active set.
    ///
    /// Its own verb rather than a widening of `set-status`, so that status
    /// stays forward-only everywhere else. Merged is refused: merged-ness is
    /// read back from git, so reopening it would not stick.
    Reopen {
        id: String,
    },
    /// Delete a feature's record from the plan. `wontfix` is a verdict, not a
    /// delete — reach for whichever of the two fits.
    ///
    /// `set-status <id> wontfix` says a decision was taken about real work: the
    /// record moves to the archive, `archive-status` counts it, and `reopen`
    /// undoes the decision. `remove-feature` says the record should never have
    /// existed — a mistyped id, a throwaway from exercising the CLI, a
    /// duplicate filed by two sessions — and leaves nothing behind to count or
    /// reopen. Using `wontfix` for the second corrupts what both of those
    /// answers mean.
    ///
    /// Refused while another feature depends on the id, or a group lists it as
    /// a child, names it as its scout feature, or has it in a parallel group —
    /// the refusal says which of those holds it. Undo one with
    /// `git -C <store> revert`: the plan is a git repository and the delete is
    /// one commit.
    RemoveFeature {
        id: String,
    },
    SetBranch {
        id: String,
        sha: String,
    },
    SetCi {
        id: String,
        #[arg(long)]
        green: Option<bool>,
        #[arg(long)]
        collected: Option<u32>,
        #[arg(long)]
        executed: Option<u32>,
    },
    SetReview {
        id: String,
        verdict: GateVerdict,
    },
    AddDependency {
        feature: String,
        #[arg(short = 'd', long = "depends-on")]
        depends_on: String,
    },
    RemoveDependency {
        feature: String,
        #[arg(short = 'd', long = "depends-on")]
        depends_on: String,
    },
    /// `--safe` takes an explicit true/false: clearing the flag has to be
    /// expressible, and clap's default `bool` action is a valueless SetTrue.
    SetParallelSafe {
        id: String,
        #[arg(long, action = clap::ArgAction::Set)]
        safe: bool,
    },
    SetParallelGroup {
        id: String,
        #[arg(long)]
        group: Option<String>,
    },
    SetKind {
        id: String,
        #[arg(value_parser = kind_value_parser())]
        kind: FeatureKind,
    },
    SetRisk {
        id: String,
        risk: u8,
    },
    SetHandoff {
        id: String,
        #[arg(allow_hyphen_values = true)]
        handoff: String,
    },
    SetProblem {
        id: String,
        #[arg(allow_hyphen_values = true)]
        problem: String,
    },
    SetSpecQuality {
        id: String,
        #[arg(allow_hyphen_values = true)]
        quality: Option<String>,
    },
    SetTouchpoints {
        id: String,
        #[arg(value_delimiter = ',', allow_hyphen_values = true)]
        touchpoints: Vec<String>,
    },
    SetTestSurfaces {
        id: String,
        #[arg(value_delimiter = ',', allow_hyphen_values = true)]
        surfaces: Vec<String>,
    },
    /// Set acceptance criteria (repeat --criterion for values containing commas).
    /// A criterion may begin with a dash — describing a flag is the common case.
    SetCriteria {
        id: String,
        #[arg(long = "criterion", allow_hyphen_values = true)]
        criteria: Vec<String>,
    },
    /// Set the test plan (repeat --step for values containing commas). A step
    /// may begin with a dash, same as a criterion.
    SetTestPlan {
        id: String,
        #[arg(long = "step", allow_hyphen_values = true)]
        steps: Vec<String>,
    },
    ListFeatures,
    ShowFeature {
        id: String,
    },

    // --- Group commands ---
    /// Create a group. Default completion rule is "all children done"; pass
    /// --completion any for "any child done", or --n-of-m <N> for "at least
    /// N children done" (overrides --completion).
    AddGroup {
        id: String,
        #[arg(long, allow_hyphen_values = true)]
        name: String,
        #[arg(long, allow_hyphen_values = true)]
        goal: String,
        #[arg(long, default_value = "all")]
        completion: String,
        #[arg(long)]
        n_of_m: Option<u32>,
    },
    GroupAddFeature {
        group_id: String,
        feature_id: String,
    },
    GroupRemoveFeature {
        group_id: String,
        feature_id: String,
    },
    /// Nest `child_id` inside `parent_id` (what used to be release-add-phase,
    /// generalized to any depth).
    GroupAddChild {
        parent_id: String,
        child_id: String,
    },
    GroupRemoveChild {
        parent_id: String,
        child_id: String,
    },
    SetGroupDepends {
        group_id: String,
        #[arg(short = 'd', long = "depends-on")]
        depends_on: String,
    },
    RemoveGroupDepends {
        group_id: String,
        #[arg(short = 'd', long = "depends-on")]
        depends_on: String,
    },
    SetGroupParallel {
        group_id: String,
        #[arg(long, action = clap::ArgAction::Set)]
        parallel: bool,
    },
    SetGroupSerializationReason {
        group_id: String,
        #[arg(allow_hyphen_values = true)]
        reason: Option<String>,
    },
    SetGroupScoutFeature {
        group_id: String,
        feature_id: Option<String>,
    },
    AddParallelGroup {
        group_id: String,
        group_name: String,
        #[arg(value_delimiter = ',')]
        feature_ids: Vec<String>,
    },
    RemoveParallelGroup {
        group_id: String,
        group_name: String,
    },
    ListGroups,
    ShowGroup {
        id: String,
    },

    // --- Query commands ---
    ShowReady,
    ShowWaterfall,
    /// The whole plan in one call: counts, what is ready, the group/feature
    /// DAG, and the loop to work it.
    ///
    /// Deliberately self-teaching. An agent handed only this output should be
    /// able to act correctly with no skill installed and no other context —
    /// which is why it prints the commands rather than assuming they are
    /// known. Read-only, and safe to run at any time.
    ShowPlan {
        /// Emit the same content as JSON, for consumption rather than reading.
        #[arg(long)]
        json: bool,
    },
    CheckMergeReady {
        id: String,
    },
    CheckGroupComplete {
        id: String,
    },
    /// What the archive holds, by the month each record completed in.
    ///
    /// The query the `archive/<YYYY>/<MM>` layout exists to answer — "what
    /// shipped in August" — and the counterpart of the plan views, which show
    /// only what is still open. Read-only, and it opens no file and spawns no
    /// git: a load already read the archive's directory names, which is the
    /// whole of what this reports.
    ArchiveStatus {
        /// One month, as `YYYY-MM`, listed by id instead of counted.
        #[arg(long)]
        month: Option<String>,
        /// Emit the same content as JSON, for consumption rather than reading.
        #[arg(long)]
        json: bool,
    },
    /// The CI logs this node has written, and the policy that trims them.
    ///
    /// A group rather than two flat commands because both halves address the
    /// same log root, and because §2 of the multimaster design names more of
    /// them (`forgectl ci log <run-id>`) than this ships.
    Ci {
        #[command(subcommand)]
        command: CiCommands,
    },
    /// This node's identity: the Ed25519 key whose fingerprint is the node id.
    ///
    /// A group for the same reason `ci` is one, and because §9 of the
    /// multimaster design names more of it (`node pair | join | list |
    /// remove`) than this ships: those are admission and discovery, and they
    /// land with the roster.
    Node {
        #[command(subcommand)]
        command: NodeCommands,
    },
    /// This node's own protocol-version report (§8, §9): announce this
    /// node's resolved `forge_protocol_version` into its own plan store, as
    /// `refs/forge/<node-id>/protocol-version`, and print it alongside the
    /// range of versions this build will still sync with.
    ///
    /// Named to match `docs/technical/multimaster-forge.md`'s own command
    /// (`ssh <peer> forgectl peer-status`), though nothing here dials ssh
    /// yet — see `forge_core::protocol`'s module docs for why a ref stands
    /// in for that channel today. `node sync-plan` is the command that reads
    /// this ref back out of a peer's plan store.
    ///
    /// Needs this node's key the same way `node claim` does: the ref it
    /// writes lives in this node's own namespace, and there is no namespace
    /// without an id.
    PeerStatus,
    /// Run one CI step at one commit on this node, and say what it concluded.
    ///
    /// Deliberately stateless: `(sha, step, image)` in, a conclusion out. It
    /// takes no feature id, reads no plan, and `run()` answers it *before* the
    /// plan store is loaded — so a machine holding none of this project's
    /// bookkeeping can be dispatched to over ssh with the step definition on
    /// stdin — `ssh builder 'cd /srv/ctl && forgectl ci-exec --sha <sha> --step -'
    /// < step.yaml`. A fenced block is deliberately not used: clap renders this
    /// doc comment as `--help` text, where one would arrive as literal
    /// backticks on a single joined line.
    ///
    /// Passing `--db` alongside it is refused rather than ignored, because a
    /// caller who thinks this reads the plan has misunderstood what it is for.
    ///
    /// Exit status follows the table in `forge_core::exit`: a step that ran is
    /// an answered question, so both conclusions exit 0 and the conclusion is
    /// on stdout — the same split `run-ci` already makes. A node with no free
    /// slot exits 6, having done nothing at all.
    CiExec {
        /// The commit to test. Anything `git worktree add` accepts.
        #[arg(long)]
        sha: String,
        /// A step definition in flow YAML (a `steps:` list of exactly one).
        /// `-` reads it from stdin.
        #[arg(long)]
        step: String,
        /// The container image the step is meant to run in.
        ///
        /// Recorded in the run log and nothing else today: the step is spawned
        /// on the host. `ci-runs-unconfined` is the feature that makes this
        /// load-bearing, and `forge_ci::exec` names the one call it wraps.
        #[arg(long)]
        image: Option<String>,
        /// Repository to make the throwaway worktree from. Defaults to the
        /// working directory, which is what an ssh caller lands in.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// How many CI steps this node runs at once.
        ///
        /// The flag is the whole of the setting: nothing in the plan or the
        /// config file names a slot count, because a node's capacity is a
        /// property of the node and this command cannot read the plan.
        #[arg(long, default_value_t = 1)]
        slots: usize,
        /// Where the JSONL run log goes. Defaults to this node's CI log root.
        #[arg(long)]
        log_root: Option<PathBuf>,
        /// Where the throwaway worktree is made. Defaults to this node's
        /// scratch directory.
        #[arg(long)]
        work_root: Option<PathBuf>,
        /// Where the slot files live. Defaults to this node's scratch
        /// directory. Two callers sharing a node must share this.
        #[arg(long)]
        slot_dir: Option<PathBuf>,
        /// Emit the report as JSON, for consumption rather than reading.
        #[arg(long)]
        json: bool,
    },
    /// Publish a step so any node's `ci-worker` can pull it — the enqueuing
    /// half of `ci-worker-pull-loop`
    /// (`docs/technical/multimaster-forge.md` §6).
    ///
    /// Reads and writes the plan store (`--db`), unlike `ci-exec`: a queue
    /// entry is coordination state, and coordination state is what the plan
    /// store's ephemeral ref namespaces are for
    /// (`forge_core::ci_queue`'s module docs).
    ///
    /// **Non-negotiable ordering** (criterion 2): every `--peer-repo` is
    /// pushed the named job ref *before* the queue entry is written, and if
    /// any one push fails, nothing is queued at all — see
    /// `forge_core::ci_queue::enqueue`'s doc comment for why reversing this
    /// is the "job visible but tree unreachable" race the whole design
    /// exists to prevent, and `crates/core/src/ci_queue.rs`'s own tests for a
    /// demonstration of what the reversed order actually does.
    CiEnqueue {
        /// The commit to queue. Anything `git worktree add` accepts.
        #[arg(long)]
        sha: String,
        /// A step definition in flow YAML (a `steps:` list of exactly one),
        /// same shape `ci-exec --step` reads. `-` reads it from stdin.
        #[arg(long)]
        step: String,
        /// The workflow name a recorded result is filed under
        /// (`ci/<sha>/<workflow>-<hash>/<step>.yaml`,
        /// `forge_core::plan::results`). Defaults to `"ci"`, the one name
        /// this project's own `CiSection` can produce today.
        #[arg(long, default_value = "ci")]
        workflow: String,
        /// The container image a worker runs the step in. Required, the same
        /// reason `ci-exec --image` is: there is no unconfined fallback
        /// (`ci-runs-unconfined`).
        #[arg(long)]
        image: Option<String>,
        /// Repository the commit already lives in. Defaults to the working
        /// directory.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// A peer whose *code* repository must have `sha` pushed to it before
        /// this job is queued, as `<node-id>=<path-to-its-code-repo>`.
        /// Repeatable. Deliberately a different flag from `--peer` (which
        /// names a peer's *plan store*): the two repositories are not
        /// interchangeable — see `forge_core::ci_queue`'s module docs.
        #[arg(long = "peer-repo")]
        peer_repos: Vec<String>,
        /// Emit the queued job as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Claim and run one queued step, pulled rather than dispatched — the
    /// worker half of `ci-worker-pull-loop`
    /// (`docs/technical/multimaster-forge.md` §6): "every node runs a
    /// `ci-worker` loop that claims queued steps whose `runs-on` labels it
    /// has and for which it has a free slot."
    ///
    /// One invocation is one pass, the same short-lived shape as every other
    /// forgectl command: it looks at every job this node and its named peers
    /// have queued, keeps the ones this node's labels satisfy, and claims and
    /// runs the earliest one nobody else already holds — see
    /// `forge_ci::worker`'s module docs for exactly how "claims" and "runs"
    /// are the acknowledged claim protocol and `ci-exec`, not new mechanisms.
    /// A loop that keeps capacity fed is an operator's `while true; do
    /// forgectl ci-worker …; done`, not something this command does itself.
    CiWorker {
        /// A peer this node can reach, as `<node-id>=<path-to-its-plan-store>`
        /// — the same `--peer` shape `node claim`/`who-holds`/`sync-plan`
        /// already use. Repeatable: both where this node looks for queued
        /// jobs beyond its own namespace, and who the claim-ack round trip
        /// asks.
        #[arg(long = "peer")]
        peers: Vec<String>,
        /// How many CI steps this node runs at once. Same flag and the same
        /// meaning as `ci-exec --slots`.
        #[arg(long, default_value_t = 1)]
        slots: usize,
        /// The code repository to build a worktree from. Defaults to the
        /// working directory.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Seconds to wait for a peer to answer a claim before treating it as
        /// unreachable (§5's `T`). Same default as `node claim`.
        #[arg(long, default_value_t = 30)]
        ack_timeout_secs: u64,
        /// Seconds an owner may go unreachable before its claim on a job
        /// expires (§5's `X`). Same default as `node claim`.
        #[arg(long, default_value_t = 600)]
        lease_secs: u64,
        /// Where the JSONL run log goes. Defaults to this node's CI log root.
        #[arg(long)]
        log_root: Option<PathBuf>,
        /// Where the throwaway worktree is made. Defaults to this node's
        /// scratch directory.
        #[arg(long)]
        work_root: Option<PathBuf>,
        /// Where the slot files live. Defaults to this node's scratch
        /// directory — the same default `ci-exec` uses, so a worker and a
        /// manual `ci-exec` on one node share one capacity count rather than
        /// each believing it owns the whole of it.
        #[arg(long)]
        slot_dir: Option<PathBuf>,
        /// Emit the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The forced ssh command an admitted peer's `authorized_keys` entry
    /// names (`docs/technical/multimaster-forge.md` §7) — "the honest sense
    /// in which forgectl is a git server" (this feature's handoff note).
    ///
    /// Reads `SSH_ORIGINAL_COMMAND` the way sshd sets it for a forced
    /// command, refuses anything but `git-upload-pack`/`git-receive-pack` on
    /// exactly `--repo`, and execs the real `git` subprocess with stdio
    /// inherited so the client on the other end of the pipe is talking to
    /// git itself. `--node` names whose namespace a `receive-pack` may write
    /// to (`refs/forge/<node>/*`); it is not authenticated here — the ssh
    /// key that reached this forced command already *is* the authentication,
    /// the same as any `authorized_keys` forced command anywhere.
    ///
    /// Never run by a human directly: `forgectl node join`/`node pair` write
    /// the `command="…"` line that invokes this, and an operator only ever
    /// sees it in `cat authorized_keys`.
    GitServe {
        /// The node id this key was admitted under — whose `refs/forge/*`
        /// namespace a `receive-pack` through this invocation may write to.
        #[arg(long)]
        node: String,
        /// The one bare repository this key may reach. A request naming any
        /// other path is refused, even if it is also a forge repo this host
        /// serves.
        #[arg(long)]
        repo: PathBuf,
    },
    /// The `git merge-driver` for the plan repo's per-entity YAML files —
    /// registered via `merge.forgectl-plan.driver` (see
    /// `forge_core::plan::merge_driver::configure`) and dispatched by
    /// `.gitattributes`, never typed by a human. Positional order matches
    /// git's own contract for `merge.<name>.driver`: `%O %A %B %L %P`
    /// (ancestor, current, other, conflict-marker size, pathname).
    ///
    /// Handled at the very top of `run()`, ahead of config resolution and any
    /// database load — like `GitServe`, this reads no plan config, and it is
    /// invoked by git from an arbitrary working directory during a merge, not
    /// from wherever a `--db` would resolve against.
    PlanMergeDriver {
        ancestor: PathBuf,
        current: PathBuf,
        other: PathBuf,
        marker_size: String,
        path: String,
    },
    Export,
    /// Import a database previously produced by `export`, restoring it from JSON.
    ///
    /// Handled before the normal database load in `run()`, so it works even
    /// when the on-disk database is unreadable — the schema-mismatch case
    /// this exists to fix. Only an exact schema-version match imports today;
    /// there is no cross-version migration yet.
    Import {
        /// JSON file to import; omit to read from stdin.
        path: Option<PathBuf>,
        /// Overwrite an existing database file.
        #[arg(long)]
        force: bool,
    },
    Shell,

    // --- Tier 1: Local sync ---
    /// Sync feature branch state from local git
    SyncBranch {
        id: String,
    },
    /// Run CI command on feature branch
    RunCi {
        id: String,
    },
    /// Run review checks and record verdict
    SyncReview {
        id: String,
    },
    /// Full sync: branch + CI + review
    SyncAll {
        id: String,
    },
    /// Sync all non-terminal features
    SyncAllFeatures,

    // --- Worktree lifecycle ---
    /// Create worktree + branch from main if not exists
    EnsureWorktree {
        id: String,
        #[arg(long)]
        allow_dirty: bool,
    },
    /// Show worktree path for a feature
    FindWorktree {
        id: String,
    },
    /// Remove worktrees for merged/wontfix features
    CleanupWorktrees,
    /// Show dirty/detached status for all feature worktrees
    WorktreeStatus,

    // --- Tier 2: Selection ---
    /// Report uncommitted work sitting in the trunk working tree.
    ///
    /// Exits non-zero when the tree is dirty, so a script or hook can branch
    /// on it. Names the feature whose declared touchpoints each path falls in,
    /// so the report says where the work probably belongs.
    CheckClean,
    /// Where the working tree stands relative to the forge. Exit code is the
    /// answer: 0 clean, 1 dirty, 128 not applicable.
    TreeStatus {
        /// Stable line-oriented `key value` output for scripts.
        #[arg(long, conflicts_with = "json")]
        porcelain: bool,
        /// The same content as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Pick the best feature to develop next
    SelectNext {
        /// Hand out work even though trunk has uncommitted changes.
        #[arg(long)]
        allow_dirty: bool,
        /// Take the selected feature: record this caller as `claimed_by` and
        /// advance it to `in-progress` if it hasn't started yet.
        #[arg(long)]
        claim: bool,
    },
    /// Pick primary + speculative features
    SelectBatch {
        #[arg(long, default_value = "2")]
        max_speculative: usize,
        #[arg(long)]
        allow_dirty: bool,
        /// Claim the primary pick (not the speculative ones — those stay
        /// available for whoever actually calls select-next/select-batch on
        /// them next).
        #[arg(long)]
        claim: bool,
        /// List every ready feature the wave left out and the full reason —
        /// not parallel-safe, same group as the primary, a touchpoint
        /// conflict (naming the paths), or claimed by someone else. Answers
        /// "why is my wave narrow" in full; the plain output only names the
        /// touchpoint conflicts and, when the wave is down to one, the
        /// single most common cause.
        #[arg(long)]
        explain: bool,
    },
    /// Take the claim on the feature named here, rather than on whatever the
    /// selectors would have picked.
    ///
    /// The selectors take no id: `select-next` and `select-batch` choose by
    /// plan order and risk, so an operator fanning out across a wave they
    /// picked themselves — by touchpoint, which is the method the workflow
    /// skill prescribes and which nothing in forgectl computes — could reach
    /// their features only by claiming everything ahead of them in the ready
    /// order first. On 2026-08-24 three features were worked in parallel
    /// worktrees while the ledger showed all three unclaimed, and the
    /// workaround was hand-writing `claimed_by`/`claimed_at` into the derived
    /// sidecar. This is the command that makes that unnecessary.
    ///
    /// Deliberately *not* subject to the dirty-trunk refusal that
    /// `select-next`, `select-batch` and `ensure-worktree` carry. That guard
    /// exists because starting fresh work on a dirty trunk strands the edits
    /// already sitting there; claiming hands out no work, creates no branch
    /// and no worktree — it records who holds a feature, which is a fact worth
    /// recording precisely when the tree is in a state somebody has to sort
    /// out.
    Claim {
        id: String,
    },
    /// Give up a claim, without merging the feature or waiting out its lease.
    ///
    /// Until this existed the only two exits from a live claim were
    /// `merge-feature` and the four-hour lease expiring, so an agent that
    /// ended a session cleanly without finishing — or decided the feature was
    /// misspecified — left it locked to itself for four hours, with no
    /// recourse but waiting or hand-editing the sidecar.
    ///
    /// Status is left exactly as found: a feature that reached `coded` is
    /// still coded once nobody holds it, and rewinding it here would throw
    /// away the one record of how far the work actually got.
    ReleaseClaim {
        id: String,
        /// Release a claim somebody else still holds. The refusal without
        /// this flag is the whole safety of the command — two sessions each
        /// releasing the other's claim is the race a lease exists to prevent —
        /// but an operator clearing up after a session that died still needs
        /// a way through, and hand-editing the sidecar was the way before.
        #[arg(long)]
        force: bool,
    },
    /// Show where a feature sits in the execution queue
    PlanPosition {
        id: String,
    },
    /// Dashboard: counts by status, group completion
    StatusSummary,

    // --- Tier 3: Mutation workflows ---
    /// Merge a ready feature's branch into main
    MergeFeature {
        id: String,
        /// Keep the merge local; skip the push to origin that otherwise
        /// follows a successful merge automatically.
        #[arg(long)]
        no_push: bool,
    },
    /// Push a branch to origin — the configured trunk unless one is named
    Backup {
        /// The branch to push. Defaults to the configured trunk, which this
        /// command resolves itself: naming one is for backing up a
        /// long-running feature branch that is not merge-ready yet.
        branch: Option<String>,
    },
    /// Validate a feature (check deps, phase assignment, criteria)
    ValidateFeature {
        id: String,
    },

    // --- Tier 4: Auto loop ---
    /// One iteration of the auto loop
    Tick {
        #[arg(long)]
        allow_dirty: bool,
    },
    /// Run auto loop for N iterations (default: forever)
    AutoLoop {
        #[arg(long, default_value = "0")]
        max: u32,
        #[arg(long)]
        allow_dirty: bool,
    },
    /// Re-run CI on stalled features
    RetryStalled,
    /// Auto-fix based on merge-ready reasons
    Remediate {
        id: String,
    },
    /// Suggest what to unblock when nothing is ready
    IdleWork,

    // --- Tier 5: Audit ---
    /// Check all features for compliance
    AuditFeatures,
    /// Check all groups for compliance
    AuditGroups,
    /// Check all gate verdicts are fresh
    AuditGates,

    // --- Priority management ---
    /// Move feature to earliest phase where deps are satisfied
    Bump {
        id: String,
    },
    /// Mark feature for immediate parallel execution (bypasses phase ordering)
    BumpNow {
        id: String,
    },
    /// Clear bumped_now flag
    ClearBumpNow {
        id: String,
    },

    // --- Adhoc work ---
    /// Capture uncommitted trunk work as a feature branch.
    ///
    /// The path back into the plan for work that was done before anyone
    /// registered a feature for it: commits the working tree onto a new
    /// branch, leaves trunk clean, and records the result in the ledger.
    Capture {
        id: String,
        /// Commit subject. Defaults to one naming the feature.
        #[arg(long, short = 'm', allow_hyphen_values = true)]
        message: Option<String>,
        /// Push the new branch to origin. Off by default: capture is local.
        #[arg(long)]
        push: bool,
        /// Report what would be captured and stop.
        #[arg(long)]
        dry_run: bool,
        /// Limit the capture to these paths; the rest stays dirty on trunk.
        #[arg(last = true, allow_hyphen_values = true)]
        pathspecs: Vec<String>,
    },
    /// Create adhoc feature (no phase, minimal metadata, for exploration)
    AdhocStart {
        id: String,
        branch: String,
    },
    /// List all adhoc features
    AdhocStatus,
    /// Integrate adhoc feature into a group after exploration
    AdhocIntegrate {
        id: String,
        group: String,
    },

    // --- Configuration ---
    /// Set the CI command (shell command run on feature branch)
    SetCiCommand {
        #[arg(allow_hyphen_values = true)]
        command: String,
    },
    /// Show the current CI command
    ShowCiCommand,
    /// Set the trunk branch (default: main) worktrees/merge/sync target
    SetDefaultBranch {
        branch: String,
    },
    /// Show the effective trunk branch (main if unset)
    ShowDefaultBranch,
    /// Show which capabilities this caller holds and what they unlock
    ShowCapabilities,
}

/// The `forgectl ci` group: what this node's CI logs hold, and what may leave.
///
/// The first nested subcommand in the binary. `command_name` derives the
/// printed name from the derived `Debug`, so a refusal would call either of
/// these "ci" rather than "ci grep" — cosmetic only, because both are ungated
/// and nothing else prints it.
#[derive(Subcommand, Debug)]
enum CiCommands {
    /// Search every CI log partition for a substring, oldest run first.
    ///
    /// A substring, not a regular expression: what this adds over `grep -r`
    /// over the same root is the run id, the date, and reading the compressed
    /// partitions — so an answer never depends on how old a file is. An
    /// operator who wants a pattern has `grep -rE` and the layout is built to
    /// keep that working.
    Grep {
        #[arg(allow_hyphen_values = true)]
        pattern: String,
        /// Emit the same content as JSON, for consumption rather than reading.
        #[arg(long)]
        json: bool,
    },
    /// Apply the configured retention and compression policy to the log root.
    ///
    /// The operator's handle on the same pass a CI run applies for itself.
    /// Retention lives here rather than in a cron job running `find -delete`
    /// because this is the code that knows which day still holds the run a
    /// live gate verdict came out of.
    Prune {
        /// Say what would go, and remove nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

/// The `forgectl node` group: this node's key, and what is built on it.
#[derive(Subcommand, Debug)]
enum NodeCommands {
    /// Generate this node's Ed25519 key if it does not have one, and print it.
    ///
    /// Idempotent: run twice, and the second run reads the first key back
    /// rather than replacing the identity. Nothing else in forgectl creates a
    /// key, and nothing requires one — a checkout that never runs this selects,
    /// merges and saves as it always did, with the bare agent name in place of
    /// `<node-id>/<agent-name>`. Claims are the one thing that did change, and
    /// not because of the key: an unnamed caller is now one *process*, so it
    /// cannot take a claim another unnamed process holds, nor give its own back
    /// without `--force`. Running this early is what makes a later `node join` a
    /// config change rather than a re-identify.
    Init,
    /// Print this node's id, its fingerprint, its public key, and what signs
    /// with it.
    Show,
    /// Open a one-time pairing listener (§7): a joiner that presents the
    /// printed code within the TTL is admitted to the whole fleet.
    ///
    /// Defaults are the security, not conveniences, per §7: loopback bind,
    /// a ten-minute TTL, one claim then closed. `--listen` is the explicit
    /// opt-in to bind beyond loopback — never the default in any code path.
    /// `--port 0` (the default) asks the OS for an ephemeral port; a fixed
    /// port is only ever what the operator names.
    Pair {
        /// Bind beyond loopback, at this address — an explicit opt-in.
        /// Absent means `127.0.0.1`.
        #[arg(long)]
        listen: Option<String>,
        /// Port to bind. `0` (the default) asks the OS for an ephemeral one;
        /// the bound address is printed either way.
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Minutes the listener stays open for an unclaimed code.
        #[arg(long, default_value_t = 10)]
        ttl_mins: u64,
        /// Also accept the unattended door (`--unattended` on `node join`):
        /// `HMAC(secret, pubkey ‖ timestamp)`, where `secret` comes from the
        /// env var `cluster.secret_env` names in the global config — never
        /// written to a file, and used for admission only. Refused up front
        /// when that key names no env var, or the env var is unset, so this
        /// flag is never a silent no-op.
        #[arg(long)]
        allow_unattended: bool,
        /// Seconds of clock skew an unattended proof's timestamp may carry.
        #[arg(long, default_value_t = 300)]
        max_skew_secs: u64,
        /// Where this node's own `authorized_keys` lives. Required, with no
        /// default — see `resolve_authorized_keys_path` for why a default
        /// pointing at a real credentials file is refused on purpose.
        #[arg(long)]
        authorized_keys: Option<PathBuf>,
    },
    /// Present a pairing code (or the unattended secret) to `addr` — the
    /// `host:port` [`NodeCommands::Pair`] printed — and be admitted.
    ///
    /// On success, both sides learn the other: the pairing node commits
    /// `peers/<this-node-id>.yaml` to its own plan store and reconciles its
    /// `authorized_keys`; this node commits `peers/<pairing-node-id>.yaml` to
    /// *its* plan store and reconciles its own `authorized_keys` too — the
    /// fleet's trust is uniform, so admission runs both directions from one
    /// exchange.
    Join {
        /// `host:port` of the peer's open `node pair` listener.
        addr: String,
        /// The code `node pair` printed. Required unless `--unattended`.
        #[arg(long)]
        code: Option<String>,
        /// Use the unattended door instead of a code: the env var
        /// `cluster.secret_env` names, read fresh at the moment of the
        /// attempt and never written anywhere.
        #[arg(long)]
        unattended: bool,
        /// This node's label in the roster entry the pairing node writes.
        #[arg(long, default_value = "")]
        label: String,
        /// Where this node's own `authorized_keys` lives. Required, with no
        /// default.
        #[arg(long)]
        authorized_keys: Option<PathBuf>,
    },
    /// List the fleet roster committed in the plan store, and classify this
    /// project's bootstrap seeds (`.forgectl.yaml`'s `peers:`) against it —
    /// §7's "a URL whose key is not in the roster is refused, like an
    /// unknown `known_hosts` entry".
    List,
    /// Revoke `id`: remove its roster entry and commit the removal.
    ///
    /// "Revocation is removing the roster entry" (§7) — every node drops the
    /// key on its next [`NodeCommands::ReconcileKeys`], which this also runs
    /// for this node's own `authorized_keys` immediately.
    Remove {
        id: String,
        /// Where this node's own `authorized_keys` lives. Required, with no
        /// default.
        #[arg(long)]
        authorized_keys: Option<PathBuf>,
    },
    /// Rewrite this node's managed block of `authorized_keys` so it holds
    /// exactly one forced-command line per current roster entry.
    ///
    /// The primitive "every node drops the key on its next sync" (§7) is
    /// built on: there is no sync daemon in this workspace yet (see
    /// `tests/support/multinode.rs`), so "next sync" is the next time a node
    /// pulls the roster and runs this.
    ReconcileKeys {
        /// Where this node's own `authorized_keys` lives. Required, with no
        /// default.
        #[arg(long)]
        authorized_keys: Option<PathBuf>,
    },
    /// Attempt to hold `task` under the peer-acknowledged claim protocol
    /// (`docs/technical/multimaster-forge.md` §2 and §5): write this node's
    /// own `refs/forge/<node-id>/claim/<task>`, ask every named peer, and
    /// hold only once every peer that answered has acked.
    ///
    /// A separate mechanism from `claim`/`release-claim`: those record a
    /// single-store lease on a *feature*; this is the multi-node, git-ref
    /// protocol for a *task* (a feature id or a CI step, per §2's ref
    /// layout) that several isomorphic nodes may race for. Peers are named
    /// explicitly with `--peer` because §7's roster and pairing have not
    /// landed — there is no discovery yet, only the direct channel this
    /// flag stands in for.
    ///
    /// Exits [`forge_core::exit::EXIT_REFUSED`] and prints the winner on a
    /// nack: the loser must not start the work it asked to hold.
    Claim {
        /// The task id: a feature id, or any other name the caller and its
        /// peers agree on.
        task: String,
        /// One peer this node can reach, as `<node-id>=<path-to-its-plan-store>`.
        /// Repeatable. `<path>` is read and written directly (see the
        /// module docs on `forge_core::claim_ack` for why a filesystem path
        /// stands in for an ssh peer here).
        #[arg(long = "peer")]
        peers: Vec<String>,
        /// Seconds to wait for a peer to answer before treating it as
        /// unreachable and skipping it (§5's `T`).
        #[arg(long, default_value_t = 30)]
        ack_timeout_secs: u64,
        /// Seconds an owner may go unreachable before its claim on this task
        /// expires and becomes claimable (§5's `X`). Liveness-based: a
        /// reachable owner's claim never expires however old it is.
        #[arg(long, default_value_t = 600)]
        lease_secs: u64,
    },
    /// Delete every claim this node's own namespace holds whose recorded
    /// agent is `agent` — "a node releases the claims of any local agent
    /// that dies" (§5). This node's own refs only: a node has no way to
    /// release a claim it does not own.
    ///
    /// Nothing calls this automatically today; it is the primitive whatever
    /// detects a local agent's death is meant to call. See
    /// `forge_core::claim_ack::release_claims_of_dead_agent`.
    ReleaseAgentClaims { agent: String },
    /// Fold every namespace this node can currently see for `task` and print
    /// who holds it — read-only: writes nothing, asks no peer. `--peer`
    /// controls only which other nodes' reachability this counts toward the
    /// liveness lease, the same as `claim`.
    WhoHolds {
        task: String,
        #[arg(long = "peer")]
        peers: Vec<String>,
        #[arg(long, default_value_t = 600)]
        lease_secs: u64,
    },
    /// Pull the plan branch from one peer's plan store into this node's own
    /// — the production twin of `tests/support/multinode.rs`'s
    /// `Node::sync_from`, gated by protocol-version compatibility (§8,
    /// criterion 2 of `protocol-version-negotiation`): refused outright,
    /// before any git operation touches this node's plan store, when the
    /// peer's declared protocol is outside the range `forge_core::protocol`
    /// accepts, or when the peer has never announced one at all (`forgectl
    /// peer-status` must have run there first — an unannounced peer is
    /// refused the same as an incompatible one, since compatibility cannot
    /// be confirmed either way and half-merging on a guess is exactly what
    /// this feature exists to rule out).
    ///
    /// The peer's version is read the same way `claim`'s ack round-trip
    /// reads a peer's claims today: directly out of its plan-store git
    /// repository (see `forge_core::protocol`'s module docs), because there
    /// is no live channel yet for the real `peer-status` probe to run over.
    ///
    /// Once the version check clears, the actual pull runs through
    /// [`forge_core::plan::sync_plan_from`], not a bare `git pull` — that is
    /// what gives this command `plan-merge-driver`'s whole-graph dependency
    /// cycle check for free: a cycle spanning two different feature files,
    /// which no per-file merge driver ever sees (see `merge_driver`'s module
    /// docs), is caught here and the merge is undone with `git reset --hard`
    /// rather than left in the plan. This is the one production path that
    /// exercises that check — `tests/plan_merge_driver.rs` proves it against
    /// this real subcommand, not just against the library function.
    SyncPlan {
        /// The one peer to pull from, as `<node-id>=<path-to-its-plan-store>`
        /// — the same `--peer` shape `claim`/`who-holds` already use.
        #[arg(long = "peer")]
        peer: String,
    },
}

// --- Capabilities ---
//
// Some commands re-wire the plan itself rather than record what happened to it.
// Those are gated behind a capability the caller has to present, so that an
// agent handed a single feature to implement cannot quietly reorder the DAG it
// was handed a slice of.
//
// Capabilities come from $FORGECTL_CAPS (comma- or space-separated). The value
// `all` grants everything. Leaving the variable UNSET grants the default set
// (`spec` + `plan`) so ordinary work needs no setup; setting it to the empty
// string grants nothing, which is the read-only posture.
//
// This is a guardrail, not a security boundary: any caller that can set its own
// environment can grant itself `replan`. The point is that doing so is an
// explicit, greppable act rather than an accident. $FORGECTL_AGENT, if set, is
// carried into the refusal message so the log says who was refused.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Capability {
    // Each variant's one-line description lives on `Capability::summary`, not
    // here, because that one is printed: keeping a second wording beside the
    // enum is how the printed descriptions drifted from the gate in the first
    // place. `capability_families!` is the list of what each covers.
    Spec,
    Plan,
    Replan,
    Gate,
}

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Spec => "spec",
            Capability::Plan => "plan",
            Capability::Replan => "replan",
            Capability::Gate => "gate",
        }
    }

    /// The shape of what this capability covers, in one line, above the list
    /// of commands that make it up.
    ///
    /// Hand-written prose, and the only hand-written thing either capability
    /// surface prints about a family. Two rules keep it from drifting the way
    /// the sentences it replaced did. It names no command — naming them in
    /// prose is what let the old descriptions fall behind the gate, and
    /// `no_capability_summary_names_a_command` fails the build if one
    /// reappears here. And it has to cover every member of its family, since
    /// [`Capability::commands`] prints that list directly underneath: the
    /// `plan` line says "annotate" because `set-group-serialization-reason`
    /// is in that family, and the `replan` line says "revive" because
    /// `reopen` is in its own.
    fn summary(self) -> &'static str {
        match self {
            Capability::Spec => "edit the spec of work already in the plan",
            Capability::Plan => {
                "add features and groups, place them in the tree, and annotate them"
            }
            Capability::Replan => {
                "re-wire, unplace, delete or revive planned work, and force execution order"
            }
            Capability::Gate => {
                "declare test and review verdicts, merge a feature into trunk, change the \
                 default branch, or overwrite the whole plan from a file"
            }
        }
    }

    /// Every command the gate assigns to this capability, spelled the way a
    /// caller types it.
    ///
    /// Generated from the same `capability_families!` declaration
    /// [`required_capability`] is generated from, so a command that changes
    /// family changes this list in the same commit. That covers the command
    /// names and which family each falls under, which is the part a reader
    /// turns into a command line; the sentence above the list is prose (see
    /// [`Capability::summary`]).
    fn commands(self) -> Vec<String> {
        commands_requiring(self)
    }

    fn parse(token: &str) -> Option<Capability> {
        match token {
            "spec" => Some(Capability::Spec),
            "plan" => Some(Capability::Plan),
            "replan" => Some(Capability::Replan),
            "gate" => Some(Capability::Gate),
            _ => None,
        }
    }
}

/// The capabilities granted when $FORGECTL_CAPS is unset. `replan` is
/// deliberately absent: reorganizing the plan is the thing that has to be
/// asked for.
const DEFAULT_CAPS: &[Capability] = &[Capability::Spec, Capability::Plan];

const ALL_CAPS: &[Capability] = &[
    Capability::Spec,
    Capability::Plan,
    Capability::Replan,
    Capability::Gate,
];

/// Parse a $FORGECTL_CAPS value. `None` (variable unset) yields the default set.
/// Unknown tokens are reported so a typo like `re-plan` fails loudly instead of
/// silently granting nothing.
pub fn parse_caps(raw: Option<&str>) -> Result<Vec<Capability>, String> {
    let raw = match raw {
        None => return Ok(DEFAULT_CAPS.to_vec()),
        Some(raw) => raw,
    };
    let mut caps = Vec::new();
    let mut unknown = Vec::new();
    for token in raw.split([',', ' ', '\t']).filter(|t| !t.is_empty()) {
        let token = token.trim().to_ascii_lowercase();
        if token == "all" {
            return Ok(ALL_CAPS.to_vec());
        }
        match Capability::parse(&token) {
            Some(cap) => {
                if !caps.contains(&cap) {
                    caps.push(cap);
                }
            }
            None => unknown.push(token),
        }
    }
    if !unknown.is_empty() {
        return Err(format!(
            "FORGECTL_CAPS contains unknown capabilit{}: {} (known: spec, plan, replan, gate, all)",
            if unknown.len() == 1 { "y" } else { "ies" },
            unknown.join(", "),
        ));
    }
    caps.sort();
    Ok(caps)
}

/// Declare which capability each subcommand needs — once, for everything that
/// depends on the answer.
///
/// Expands to [`required_capability`], the exhaustive match the gate consults,
/// and to `commands_requiring`, the command list `show-capabilities` and
/// `show-plan`'s footer print. Those descriptions used to be prose written out
/// beside this match, and they drifted from it: the footer said reshaping the
/// DAG "(dependencies, groups, bump)" needed `replan`, while
/// `group-add-feature` has been gated on `plan` — granted by default — since
/// the commit that introduced capabilities. `AGENTS.md` opens by telling every
/// agent to run `show-plan` before anything else, so the contradiction was
/// being read far more often than the gate was being hit. One declaration
/// removes the room for it.
///
/// Each arm matches `Commands::Foo { .. }` uniformly, whether or not `Foo`
/// actually has fields — deliberately, so a variant gaining or losing a field
/// never turns into a diff here. `unneeded_struct_pattern` disagrees for the
/// unit variants; overridden rather than fragmenting the style.
macro_rules! capability_families {
    ($($cap:expr => [$($variant:ident),* $(,)?],)*) => {
        /// The capability a command requires, or `None` if it is ungated.
        ///
        /// Ungated by design: every read-only query, and everything that
        /// records what git/CI/review actually did. Those describe reality;
        /// they don't reshape the plan, and gating them would only push agents
        /// into editing the DB by hand.
        #[allow(clippy::unneeded_struct_pattern)]
        fn required_capability(command: &Commands) -> Option<Capability> {
            match command {
                $($(Commands::$variant { .. } => $cap,)*)*
            }
        }

        /// The commands `required_capability` answers `cap` for, in the order
        /// the declaration above lists them and spelled the way a caller types
        /// them.
        fn commands_requiring(cap: Capability) -> Vec<String> {
            let mut out = Vec::new();
            $(
                if $cap == Some(cap) {
                    $(out.push(kebab_case(stringify!($variant)));)*
                }
            )*
            out
        }
    };
}

capability_families! {
    // --- Re-wiring the DAG ---
    Some(Capability::Replan) => [
        AddDependency,
        RemoveDependency,
        SetParallelSafe,
        SetParallelGroup,
        GroupRemoveFeature,
        GroupRemoveChild,
        SetGroupDepends,
        RemoveGroupDepends,
        SetGroupParallel,
        SetGroupScoutFeature,
        AddParallelGroup,
        RemoveParallelGroup,
        Bump,
        BumpNow,
        ClearBumpNow,
        // `set-status` is safe to leave ungated because it is forward-only and
        // takes only `wontfix`: an agent may drop work from the plan, never put
        // it back. `reopen` is exactly that inverse — a decision a human made
        // not to do something, undone — so it is gated like every other verb
        // that returns work to the selectable set.
        Reopen,
        AdhocIntegrate,
        // Deleting a record is filed here and not under `plan` for the reason
        // the whole family exists: `plan` adds work and `replan` re-decides
        // what the ledger holds, and taking a feature out of it is the second.
        // The family already holds the other command that destroys a record
        // rather than unwiring one: `RemoveParallelGroup`, listed above, drops
        // a whole `ParallelGroup` and its `feature_ids`. So this sits with its
        // own kind, on the side of the line that has to be asked for.
        RemoveFeature,
    ],

    // --- Adding work to the plan ---
    //
    // Placing a feature in a group lives here, not above: putting new work
    // where it belongs is part of recording it, and an agent that cannot do it
    // leaves the work ungrouped, which sorts behind everything planned.
    Some(Capability::Plan) => [
        AddFeature,
        AddGroup,
        GroupAddFeature,
        GroupAddChild,
        AdhocStart,
        Capture,
        SetGroupSerializationReason,
    ],

    // --- Specifying work already in the plan ---
    Some(Capability::Spec) => [
        SetCriteria,
        SetTestPlan,
        SetHandoff,
        SetProblem,
        SetKind,
        SetRisk,
        SetSpecQuality,
        SetTouchpoints,
        SetTestSurfaces,
    ],

    // --- Declaring a verdict binding, and acting on it ---
    //
    // A gate verdict is mutable, hand-settable state: `set-ci` and
    // `set-review` stamp it, `merge-feature` merges on the strength of it, and
    // `set-default-branch` changes which branch that verdict is even about.
    // None of the four reshapes the plan's DAG — that is what `plan` and
    // `replan` already cover — but every one of them lets a caller declare a
    // feature safe to ship, which is a stronger claim than recording what
    // git/CI actually did. `import --force` belongs beside them for the same
    // reason: it is not a read and not a record of reality either, it
    // replaces every feature and group in the store wholesale, which is a
    // strictly stronger rewrite than anything `replan` grants a name for.
    // Kept as its own family rather than folded into `replan` so that a
    // caller can be handed permission to reorder the DAG without also being
    // handed permission to declare something merge-safe, and the reverse.
    Some(Capability::Gate) => [
        SetCi,
        SetReview,
        MergeFeature,
        SetDefaultBranch,
        Import,
    ],

    // --- Ungated ---
    //
    // Listed one by one rather than caught by a `_` arm on purpose: with a
    // catch-all, a newly added command silently defaults to ungated, and the
    // one command most likely to be added here is another way to reshape the
    // plan. Exhaustiveness turns that into a compile error, so the decision has
    // to be made rather than defaulted into.
    None => [
        SetStatus,
        SetBranch,
        ListFeatures,
        ShowFeature,
        ListGroups,
        ShowGroup,
        ShowReady,
        ShowWaterfall,
        ShowPlan,
        CheckMergeReady,
        CheckGroupComplete,
        ArchiveStatus,
        // Reading this node's own CI logs, and enforcing the operator's own
        // retention policy over them: neither reshapes the plan, and `ci prune`
        // is exactly the "recording what actually happened to the disk" case
        // the ungated set is for.
        Ci,
        // Generating this node's own key and printing it: neither reshapes the
        // plan, and `node init` is the one command a caller holding no grant
        // at all has to be able to run — it is what gives that caller an
        // identity to be refused under.
        Node,
        // This node reporting its own protocol version to whoever asks: a
        // fact about this node, not a reshaping of the plan, same family as
        // `node init`/`node show` right above.
        PeerStatus,
        // Ungated because there is nothing for a capability to protect: it
        // never opens the plan store. The gate is checked before the store is
        // loaded and so before this command runs at all, which is the order
        // that lets it be ungated and stateless at the same time.
        CiExec,
        // The pull-scheduling queue and the worker that drains it
        // (`ci-worker-pull-loop`): coordination facts about who is running
        // what, in the same family as `Claim`/`Ci` just above — recording
        // and acting on operational reality, not reshaping the plan's DAG.
        CiEnqueue,
        CiWorker,
        // The forced-command entry point (`docs/technical/multimaster-forge.md`
        // §7): an admitted peer's forced ssh command *is* the gate, and it
        // reads no plan (the store it may touch is named by `--repo`, not
        // resolved from config) — the same reasoning `CiExec` is ungated for,
        // just above.
        GitServe,
        // Invoked by git itself during a merge, with git's own `%O %A %B %L
        // %P` argument contract, not a plan-shaping command a caller could
        // even name a capability for — same family as `GitServe`, and same
        // reason: intercepted before capability parsing runs at all (see
        // `run()`), so this arm is never actually reached, only required for
        // exhaustiveness.
        PlanMergeDriver,
        Export,
        Shell,
        SyncBranch,
        RunCi,
        SyncReview,
        SyncAll,
        SyncAllFeatures,
        EnsureWorktree,
        FindWorktree,
        CleanupWorktrees,
        WorktreeStatus,
        CheckClean,
        TreeStatus,
        SelectNext,
        SelectBatch,
        // Ungated for the same reason `select-next --claim` is: a claim is a
        // fact about who is working, not a reshaping of the plan, and the
        // caller told to record one is by definition the one holding no
        // capability grant worth the name.
        Claim,
        ReleaseClaim,
        PlanPosition,
        StatusSummary,
        Backup,
        ValidateFeature,
        Tick,
        AutoLoop,
        RetryStalled,
        Remediate,
        IdleWork,
        AuditFeatures,
        AuditGroups,
        AuditGates,
        AdhocStatus,
        SetCiCommand,
        ShowCiCommand,
        ShowDefaultBranch,
        ShowCapabilities,
    ],
}

/// Lay a command list out as comma-separated lines no wider than `width`,
/// each indented by `indent` spaces.
///
/// The lists are long enough that a single line would wrap wherever the
/// reader's terminal happened to end, which is the one thing a list of names
/// somebody has to type must not do.
fn wrap_commands(items: &[String], indent: usize, width: usize) -> Vec<String> {
    let pad = " ".repeat(indent);
    let mut lines = Vec::new();
    let mut line = String::new();
    for (i, item) in items.iter().enumerate() {
        let piece = if i + 1 == items.len() {
            item.clone()
        } else {
            format!("{},", item)
        };
        if line.is_empty() {
            line = format!("{}{}", pad, piece);
        } else if line.chars().count() + 1 + piece.chars().count() > width {
            lines.push(std::mem::take(&mut line));
            line = format!("{}{}", pad, piece);
        } else {
            line.push(' ');
            line.push_str(&piece);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// How `$FORGECTL_CAPS` was read, in the one wording both capability surfaces
/// use.
///
/// `show-capabilities` and `show-plan`'s footer are describing the same
/// environment variable in the same process; one function is what stops them
/// describing it differently.
fn caps_env_line(raw: Option<&str>) -> String {
    match raw {
        None => "FORGECTL_CAPS: unset (default grant)".to_string(),
        Some("") => "FORGECTL_CAPS: set but empty (no grants — read-only)".to_string(),
        Some(v) => format!("FORGECTL_CAPS: {}", v),
    }
}

/// `[yes]` or `[NO ]`: whether *this caller* holds `cap`, in the one marker
/// both capability surfaces use.
///
/// It reads the granted set, never `DEFAULT_CAPS`. The footer used to label
/// families "granted by default" / "withheld by default", which told a caller
/// running under an explicit `$FORGECTL_CAPS` about a grant it did not have.
fn held_marker(granted: &[Capability], cap: Capability) -> &'static str {
    if granted.contains(&cap) {
        "[yes]"
    } else {
        "[NO ]"
    }
}

/// The capability block `show-plan` prints at the end of its output, for the
/// grant `granted` describes.
///
/// Generated, not written here: the command names under each family and which
/// family each one falls under, from `capability_families!` by way of
/// [`Capability::commands`]; and each family's `[yes]`/`[NO ]` marker, from
/// `granted`. So the part a reader copies into a shell is the part the gate
/// itself produces, and a command that changes family changes this block in
/// the same commit.
///
/// Written here, and prose: the heading, the closing advice, and — via
/// [`Capability::summary`] — the one line above each command list. Those are
/// only as current as prose is, which is why the summary names no command and
/// a test enforces it.
///
/// What this replaced was a hand-written pair of lines that filed grouping
/// under `replan`, which the gate has never asked for it.
fn capability_footer_lines(granted: &[Capability], raw: Option<&str>) -> Vec<String> {
    let mut out = vec![format!("CAPABILITIES — {}", caps_env_line(raw))];
    for cap in ALL_CAPS {
        out.push(format!(
            "  {:<7} {:<6}{}",
            cap.as_str(),
            held_marker(granted, *cap),
            cap.summary()
        ));
        out.extend(wrap_commands(&cap.commands(), 4, 88));
    }
    // Only when there is something to write up. Under `FORGECTL_CAPS=all`
    // there is no family this caller cannot use, and advice about handing
    // refusals to the operator would be describing a refusal that cannot
    // happen.
    if ALL_CAPS.iter().any(|cap| !granted.contains(cap)) {
        out.push(
            "  A family marked [NO ] refuses this caller: write those commands up and hand"
                .to_string(),
        );
        out.push("  them to the operator rather than self-granting.".to_string());
    }
    out
}

/// The capability footer for the grant this process is actually running under.
///
/// The granted set is read from the environment here rather than threaded down
/// through `execute_command`, for the reason [`show_capabilities`] gives: the
/// value lives in the environment, nothing this process does can change it,
/// and every printer of it therefore answers from its own read.
fn capability_footer() -> Vec<String> {
    let raw = std::env::var("FORGECTL_CAPS").ok();
    match parse_caps(raw.as_deref()) {
        Ok(granted) => capability_footer_lines(&granted, raw.as_deref()),
        // Neither path that reaches `show-plan` gets here today: `run` runs
        // this same parse before it looks at the command and exits 2 on an
        // error, and `run_shell` is handed the set `run` already parsed. Kept
        // as a printable line rather than a panic, and reporting the reason
        // beats reporting a grant computed from a value that did not parse.
        Err(e) => vec![format!("CAPABILITIES — {}", e)],
    }
}

/// The subcommand name as the user typed it, for error messages.
///
/// Taken from the derived `Debug` variant name and kebab-cased the way clap
/// does, rather than a second hand-maintained match that would silently drift
/// out of sync the first time a command is renamed.
fn command_name(command: &Commands) -> String {
    let debug = format!("{:?}", command);
    kebab_case(debug.split([' ', '(', '{']).next().unwrap_or("<unknown>"))
}

/// Kebab-case a `Commands` variant name the way clap renders it as a
/// subcommand: `SetCiCommand` becomes `set-ci-command`.
fn kebab_case(variant: &str) -> String {
    let mut out = String::new();
    for (i, ch) in variant.char_indices() {
        if ch.is_ascii_uppercase() {
            if i != 0 {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Check `command` against the caller's capabilities. Returns the refusal
/// message to print when it is not permitted.
fn check_capability(
    command: &Commands,
    granted: &[Capability],
    agent: Option<&str>,
) -> Result<(), String> {
    let required = match required_capability(command) {
        None => return Ok(()),
        Some(cap) => cap,
    };
    if granted.contains(&required) {
        return Ok(());
    }
    let granted_list = if granted.is_empty() {
        "none".to_string()
    } else {
        granted
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    // Named without saying which layer named it. The agent id is
    // `<node-id>/<agent-name>` (§7) and the name half can come from
    // `$FORGECTL_AGENT`, from a global `agent_name:`, or from this process's
    // generated nonce — this function is handed the resolved string and cannot
    // tell those apart, so it does not claim to. `forgectl show-capabilities`
    // prints the same id, and `forgectl node show` is where the layers are named.
    let caller = match agent {
        Some(name) if !name.is_empty() => format!("agent '{}'", name),
        _ => "a caller that supplied no identity".to_string(),
    };
    let grant_value = {
        let mut all: Vec<&str> = granted.iter().map(|c| c.as_str()).collect();
        all.push(required.as_str());
        all.join(",")
    };
    Err(format!(
        "error: '{}' requires the '{}' capability\n  caller: {}\n  granted: {}\n  grant with: FORGECTL_CAPS={} <command>",
        command_name(command),
        required.as_str(),
        caller,
        granted_list,
        grant_value,
    ))
}

// --- Configuration ---

/// One configurable value, as `show-ci-command` and `show-default-branch` have
/// to talk about it: its name in the file, the two overrides above the file,
/// and the command that moves the deprecated plan-store copy into the file.
///
/// A struct rather than four `match` arms keyed off a string, because every
/// one of these spellings is user-visible and the compiler should be the thing
/// that notices when a key gains a flag.
struct ConfigKey {
    /// The key's path in `.forgectl.yaml`, as a reader would grep for it.
    name: &'static str,
    /// The CLI flag that overrides it, when one exists.
    flag: Option<&'static str>,
    /// The environment variable that overrides it.
    env: &'static str,
    /// The subcommand that writes it into the project file.
    setter: &'static str,
}

const TRUNK_KEY: ConfigKey = ConfigKey {
    name: "trunk",
    flag: Some("--trunk"),
    env: "FORGECTL_TRUNK",
    setter: "set-default-branch",
};

const CI_COMMAND_KEY: ConfigKey = ConfigKey {
    name: "ci.command",
    // No flag, deliberately: a CI command handed to one invocation is a CI run
    // nobody can reproduce. `set-ci-command` is how it changes.
    flag: None,
    env: "FORGECTL_CI_COMMAND",
    setter: "set-ci-command",
};

/// One sentence saying which layer answered, for stderr.
///
/// Pure, so the wording is pinned by a unit test rather than by capturing a
/// subprocess's output — and so that adding a layer cannot quietly produce a
/// sentence nobody has read.
fn provenance(
    key: &ConfigKey,
    value: &str,
    layer: forge_core::config::Layer,
    config: &forge_core::config::Config,
) -> String {
    use forge_core::config::Layer;
    match layer {
        Layer::Flag => match key.flag {
            Some(flag) => format!("{} '{}' came from the {} flag.", key.name, value, flag),
            None => format!("{} '{}' came from a command-line flag.", key.name, value),
        },
        Layer::Env => format!("{} '{}' came from ${}.", key.name, value, key.env),
        Layer::Project | Layer::Global => {
            format!(
                "{} '{}' came from {}.",
                key.name,
                value,
                layer.describe(config)
            )
        }
        // The one layer whose sentence carries an instruction, because it is
        // the one layer a reader is expected to leave. The command comes last
        // and unwrapped so that it is pasteable: a CI command full of spaces
        // has to be quoted, and quoting it inside a quoted sentence is how a
        // reader ends up pasting one apostrophe too many.
        Layer::PlanStore => format!(
            "{} '{}' came from plan.yaml in the plan store, which is deprecated. \
             Move it into {} with: forgectl {} {}",
            key.name,
            value,
            forge_core::config::PROJECT_CONFIG_NAME,
            key.setter,
            shell_quote(value),
        ),
        Layer::Default => format!(
            "{} '{}' is the built-in default; no layer sets it.",
            key.name, value
        ),
    }
}

/// A value as it would have to be typed back into a shell. Only ever used
/// inside the migration sentence above, where the value is a branch name or a
/// whole CI command and the reader is meant to be able to paste the line.
fn shell_quote(value: &str) -> String {
    match shlex::try_quote(value) {
        Ok(quoted) => quoted.into_owned(),
        // `try_quote` refuses only on an interior NUL, which no shell can
        // carry anyway; printing it raw is more honest than inventing an
        // escape for it.
        Err(_) => value.to_string(),
    }
}

/// Apply one edit to the committed `.forgectl.yaml` at the code repo root, and
/// say which file it landed in — or why it did not.
///
/// The three failures here each used to end in `std::process::exit(1)`, on the
/// grounds that afterwards the on-disk `.forgectl.yaml` and the in-memory
/// configuration disagree about what the project is configured to do, and
/// there is nothing sensible left to do with a database in that state. That
/// argument was wrong about what it was ending. Both callers are dispatch
/// arms, and inside `forgectl shell` an arm that exits ends the *session* on the
/// line that typed it: `set-ci-command` in a directory that is not a git
/// working tree skipped every remaining line of the script and dropped
/// whatever the session had changed and not yet saved — a much larger loss
/// than one stale configuration key, and the same defect [`print_tree_report`]
/// and [`BackupReport`] were pulled back from `-> !` to close.
///
/// So the failure is handed back. The arm prints it and reports
/// [`CommandOutcome::failed`], which is exit 1 — the ordinary failure code, as
/// [`forge_core::exit`] documents it: 4 and 5 belong to the plan store's save
/// outcomes and mean something specific about a different file — so a
/// command-line caller sees exactly the number it saw before.
///
/// The stale-configuration worry is answered rather than dropped: on the first
/// two failures nothing was written, and on the third the file *was* written
/// and only re-reading it failed, so the message names that file. In every
/// case the caller stops before printing that anything changed and before the
/// plan-store migration that follows, which leaves the session holding what it
/// held before the line was typed.
fn edit_project_config<F>(db: &mut Database, command: &str, edit: F) -> Result<PathBuf, String>
where
    F: FnOnce(&mut forge_core::config::ProjectConfig),
{
    let Some(root) = db.config().project_root.clone() else {
        return Err(format!(
            "{} edits {} at the code repo root, and there is no git working tree \
             here to put it in. Run it from inside the repository.",
            command,
            forge_core::config::PROJECT_CONFIG_NAME
        ));
    };
    let path = forge_core::config::update_project(&root, edit).map_err(|e| e.to_string())?;
    // The database is holding a configuration resolved *before* that write, and
    // in `forgectl shell` the next command reads it. Re-resolving is how the answer
    // this process gives after a setter matches the answer the next process
    // would give — including the case where a `--trunk` on the command line
    // goes on out-voting the file that was just edited.
    let flags = flags_from(db.config());
    match forge_core::config::resolve_from_process(&flags) {
        Ok(config) => db.set_config(config),
        Err(e) => {
            return Err(format!(
                "{} was written, but re-reading it failed: {}",
                path.display(),
                e
            ));
        }
    }
    Ok(path)
}

/// Recover the flag layer from a configuration that has already been resolved.
///
/// A value stamped `Layer::Flag` *is* the flag that was passed, so the two
/// overrides `Overrides` carries can be read back off the result rather than
/// threaded through every command arm — the same trick `run_shell` uses to
/// re-inject `--trunk` into each line it parses.
fn flags_from(config: &forge_core::config::Config) -> forge_core::config::Overrides {
    use forge_core::config::Layer;
    forge_core::config::Overrides {
        trunk: match config.trunk.layer {
            Layer::Flag => Some(config.trunk.value.clone()),
            _ => None,
        },
        plan_path: match config.plan_path.layer {
            Layer::Flag => config.plan_path.value.clone(),
            _ => None,
        },
    }
}

/// What `forgectl backup` did: which branch it pushed, and how that went.
///
/// Split out from the command arm the same way `TreeReport` is, and for the
/// same reason: the arm used to end in `std::process::exit` on failure, which
/// would have taken the test harness down with it, so the tests drive this
/// instead and the arm is left with nothing but printing and the exit code.
/// The arm hands the code back now rather than exiting — see
/// [`edit_project_config`] for what an exiting arm does to an `forgectl shell`
/// session — but the split is what lets a failed push be tested at all.
struct BackupReport {
    branch: String,
    outcome: forge_git::PushOutcome,
}

impl BackupReport {
    /// The single line the command prints. A failed push repeats git's own
    /// words rather than summarising them — "push failed" alone leaves the
    /// operator to re-run git by hand just to find out why.
    fn message(&self) -> String {
        match &self.outcome {
            forge_git::PushOutcome::Pushed => format!("pushed origin/{}", self.branch),
            forge_git::PushOutcome::NoRemote => format!(
                "no 'origin' remote configured — nothing to push {} to",
                self.branch
            ),
            forge_git::PushOutcome::Failed(err) => {
                format!("push of {} to origin failed: {}", self.branch, err)
            }
            // Worded as a refusal rather than a failure because git was never
            // run: the argument reaches `git push` in refspec position, where
            // a name like ':refs/heads/x' would delete that branch on the
            // remote and report success, so it is turned away first.
            forge_git::PushOutcome::InvalidBranch => format!(
                "'{}' is not a valid git branch name — nothing was pushed",
                self.branch
            ),
        }
    }

    /// 1, the ordinary failure code, for anything that left the branch
    /// unpushed. Missing remote included: pushing is the whole of this
    /// command's job, so having nowhere to push to is a failure of it, even
    /// though `merge-feature` reasonably treats the same outcome as a note.
    fn exit_code(&self) -> i32 {
        match self.outcome {
            forge_git::PushOutcome::Pushed => 0,
            _ => 1,
        }
    }
}

/// Push `branch`, or the configured trunk when no branch is named.
///
/// Resolving the trunk is deliberately this function's job rather than the
/// caller's: the point of the command is that a caller — a shell script, a
/// Claude Code command file — never has to know the trunk's name, ask for it,
/// or compose a push out of it.
fn backup(db: &Database, branch: Option<String>) -> BackupReport {
    let branch = branch.unwrap_or_else(|| db.effective_default_branch().to_string());
    let outcome = forge_git::git_push_to_origin(&branch);
    BackupReport { branch, outcome }
}

// --- Command execution ---

/// Run one command and say what it did.
///
/// The return used to be a bare `bool` meaning "the database is dirty, save
/// it", and it was the only thing an arm could tell its caller. So an arm that
/// refused — a merge that was not ready, an id that is not in the plan — said
/// `false`, `run` read that as "nothing to save", and the process exited 0.
/// [`CommandOutcome`] carries both facts, and
/// [`forge_core::exit`] holds the table that says which code an arm owes for
/// which kind of outcome. The short of it: a command that was asked to *do*
/// something and did not reports [`CommandOutcome::refused`] or
/// [`CommandOutcome::failed`]; a command that was asked to *answer* something
/// and answered reports [`CommandOutcome::ok`], however unwelcome the answer.
///
/// `agent`/`now` are only consulted by the handful of arms that touch claims
/// or selection (`SelectNext`, `SelectBatch`, `Tick`, `AutoLoop`) — threaded
/// through here rather than re-read per arm so every arm in one dispatch
/// agrees on who's asking and what time it is.
///
/// **Every arm answers, and no arm exits.** Three of them used to be
/// `unreachable!()`, on the grounds that `run()` handles `show-capabilities`,
/// `import` and `shell` before dispatch — which is true of `run()` and of no
/// other caller, and `run_shell` dispatches whatever the prompt parses. The
/// rule those three broke is the one that makes this match safe to reach from
/// anywhere: cover every [`Commands`] variant, and answer with a
/// [`CommandOutcome`] rather than ending the process — because in `forgectl shell`
/// ending the process ends the *session*, skipping every line after the one
/// that was typed and dropping whatever it had changed and not yet saved.
///
/// The compiler enforces the first half and nothing enforces the second, so
/// the second is checked rather than assumed.
/// `tests/shell_commands.rs` types every command the shell's help lists back
/// into one session and requires a line after all of them to still run. What
/// that holds is the dispatch itself: each command is typed once, with
/// arguments that name nothing in the plan, so an arm could still exit on a
/// path those arguments do not reach — which is exactly the shape the last two
/// exiting arms had. `set-ci-command` and `set-default-branch` exited only
/// when there was no repository to write `.forgectl.yaml` into, and the sweep
/// runs inside one; [`edit_project_config`] hands that failure back now, and
/// `a_failed_set_ci_command_ends_the_command_not_the_session` types it where
/// it fails.
fn execute_command(
    db: &mut Database,
    command: Commands,
    agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    match command {
        Commands::AddFeature {
            id,
            problem,
            branch_name,
            status,
            acceptance_criteria,
            test_plan,
            agent_handoff,
            kind,
            risk,
            touchpoints,
            test_surfaces,
        } => {
            // The id becomes the name of a file in the plan store, so it is
            // checked here — before anything is added — to give a human the
            // message at the moment they can act on it. The save-time check in
            // `plan::schema::render` is the one that cannot be gone around;
            // this one is the one that reads well.
            if let Err(why) = forge_core::plan::schema::validate_entity_id("feature", &id) {
                println!("{}", why);
                return CommandOutcome::refused();
            }
            // The same rule `set-problem` enforces, applied to the other way
            // in: a feature added with a blank problem would be a feature
            // nothing downstream can distinguish from unspecified work, and
            // the only route back would be the command that refuses to create
            // it. Checked in argument order, after the id and before the risk.
            let problem = match clean_problem(&problem) {
                Ok(text) => text,
                Err(why) => {
                    println!("{}", why);
                    return CommandOutcome::refused();
                }
            };
            if risk == 0 || risk > 10 {
                println!("Risk must be 1-10, got {}", risk);
                return CommandOutcome::refused();
            }
            if db.features.contains_key(&id) {
                println!("Feature {} already exists", id);
                return CommandOutcome::refused();
            }
            let feature = Feature {
                id: id.clone(),
                problem,
                branch_name,
                status,
                archived_at: None,
                acceptance_criteria,
                test_plan,
                agent_handoff,
                dependencies: Vec::new(),
                parallel_safe: false,
                parallel_group: None,
                kind,
                risk,
                expected_touchpoints: touchpoints,
                test_surfaces,
                branch_sha: None,
                merge_commit: None,
                draft: true,
                mergeable: false,
                branch_behind: false,
                adhoc: false,
                bumped_now: false,
                claimed_by: None,
                claimed_at: None,
                ci_checks_green: false,
                ci_tests_collected: 0,
                ci_tests_executed: 0,
                ci_head_sha: None,
                ci_run_id: None,
                review_verdict: GateVerdict::None,
                review_head_sha: None,
                spec_quality: None,
                ci_output: None,
            };
            db.add_feature(feature);
            println!("Added feature {}", id);
            CommandOutcome::changed()
        }

        Commands::SetStatus { id, status } => {
            if status != FeatureStatus::Wontfix {
                println!(
                    "set-status now only accepts wontfix — every other status is derived \
                     automatically by sync-branch/sync-all, or set by merge-feature. To mark \
                     this out of scope: forgectl set-status {} wontfix. If the record is junk \
                     rather than work you decided against, delete it instead: forgectl \
                     remove-feature {} — wontfix is a verdict, not a delete.",
                    id, id
                );
                return CommandOutcome::refused();
            }
            match db.get_feature_mut(&id) {
                Some(f) => {
                    if !Database::status_transition_valid(f.status, status) {
                        println!(
                            "Invalid transition: {} -> {} (status can only move forward)",
                            f.status, status
                        );
                        return CommandOutcome::refused();
                    }
                    f.status = status;
                    println!("Updated {} status to {}", id, f.status);
                    CommandOutcome::changed()
                }
                None => {
                    println!("Feature {} not found", id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::Reopen { id } => match db.reopen_feature(&id) {
            Ok(()) => {
                println!(
                    "{} is back in the active set as proposed. Its file leaves the \
                     archive when this command saves, and its group follows it out if \
                     that was the last open thing in it.",
                    id
                );
                CommandOutcome::changed()
            }
            Err(why) => {
                println!("{}", why);
                CommandOutcome::refused()
            }
        },

        Commands::RemoveFeature { id } => match db.remove_feature(&id) {
            Ok(()) => {
                println!(
                    "Removed feature {}. Its file leaves the plan when this command \
                     saves, in one commit whose subject is this invocation — so \
                     `git -C <store> log` says what went and `git revert` puts it back.",
                    id
                );
                CommandOutcome::changed()
            }
            Err(why) => {
                println!("{}", why);
                CommandOutcome::refused()
            }
        },

        Commands::SetBranch { id, sha } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.branch_sha = Some(sha);
                f.draft = false;
                println!("Linked branch to {}", id);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetCi {
            id,
            green,
            collected,
            executed,
        } => match db.get_feature_mut(&id) {
            Some(f) => {
                if let Some(g) = green {
                    f.ci_checks_green = g;
                }
                if let Some(c) = collected {
                    f.ci_tests_collected = c;
                }
                if let Some(e) = executed {
                    f.ci_tests_executed = e;
                }
                println!(
                    "Updated CI for {}: green={} collected={} executed={}",
                    id, f.ci_checks_green, f.ci_tests_collected, f.ci_tests_executed
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetReview { id, verdict } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.review_verdict = verdict;
                f.review_head_sha = f.branch_sha.clone();
                println!("Review for {}: {}", id, verdict);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::AddDependency {
            feature,
            depends_on,
        } => {
            if !db.features.contains_key(&depends_on) {
                println!("Dependency {} not found", depends_on);
                return CommandOutcome::refused();
            }
            if db.has_cycle(&feature, &depends_on) {
                println!("Adding {} -> {} would create a cycle", feature, depends_on);
                return CommandOutcome::refused();
            }
            match db.get_feature_mut(&feature) {
                Some(f) => {
                    if !f.dependencies.contains(&depends_on) {
                        f.dependencies.push(depends_on.clone());
                    }
                    println!("{} now depends on {}", feature, depends_on);
                    CommandOutcome::changed()
                }
                None => {
                    println!("Feature {} not found", feature);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::RemoveDependency {
            feature,
            depends_on,
        } => match db.get_feature_mut(&feature) {
            Some(f) => {
                let len = f.dependencies.len();
                f.dependencies.retain(|d| d != &depends_on);
                if f.dependencies.len() == len {
                    println!("{} does not depend on {}", feature, depends_on);
                    CommandOutcome::ok()
                } else {
                    println!("Removed dependency {} from {}", depends_on, feature);
                    CommandOutcome::changed()
                }
            }
            None => {
                println!("Feature {} not found", feature);
                CommandOutcome::refused()
            }
        },

        Commands::SetParallelSafe { id, safe } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.parallel_safe = safe;
                println!("{} parallel_safe={}", id, safe);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetParallelGroup { id, group } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.parallel_group = group.clone();
                println!(
                    "{} parallel_group={}",
                    id,
                    group.as_deref().unwrap_or("none")
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetKind { id, kind } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.kind = kind;
                println!("{} kind={}", id, f.kind);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetRisk { id, risk } => {
            if risk == 0 || risk > 10 {
                println!("Risk must be 1-10, got {}", risk);
                return CommandOutcome::refused();
            }
            match db.get_feature_mut(&id) {
                Some(f) => {
                    f.risk = risk;
                    println!("{} risk={}", id, risk);
                    CommandOutcome::changed()
                }
                None => {
                    println!("Feature {} not found", id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::SetHandoff { id, handoff } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.agent_handoff = handoff;
                println!("Updated handoff for {}", id);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetProblem { id, problem } => {
            // A problem statement can go stale, and until now the only cure
            // was hand-editing the store. It must not be curable by emptying
            // it either, which is what `clean_problem` refuses.
            //
            // The id is checked first even though the text is the cheaper
            // check: when both arguments are wrong, naming only the text would
            // send the operator to fix the argument that matters less and
            // leave them to discover the wrong id on the next attempt.
            if !db.features.contains_key(&id) {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            }
            let problem = match clean_problem(&problem) {
                Ok(text) => text,
                Err(why) => {
                    println!("{}", why);
                    return CommandOutcome::refused();
                }
            };
            let feature = db
                .get_feature_mut(&id)
                .expect("the feature was found a few lines above");
            feature.problem = problem;
            println!("Updated problem for {}", id);
            CommandOutcome::changed()
        }

        Commands::SetSpecQuality { id, quality } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.spec_quality = quality.clone();
                println!(
                    "{} spec_quality={}",
                    id,
                    quality.as_deref().unwrap_or("none")
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetTouchpoints { id, touchpoints } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.expected_touchpoints = touchpoints;
                println!("Updated touchpoints for {}", id);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetTestSurfaces { id, surfaces } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.test_surfaces = surfaces;
                println!("Updated test surfaces for {}", id);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        // Criteria gate merges, so they must be settable after creation — not
        // only via add-feature. Repeated flags rather than a comma-delimited
        // list, since criteria routinely contain commas.
        Commands::SetCriteria { id, criteria } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.acceptance_criteria = criteria;
                println!(
                    "Updated acceptance criteria for {} ({} item(s))",
                    id,
                    f.acceptance_criteria.len()
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetTestPlan { id, steps } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.test_plan = steps;
                println!(
                    "Updated test plan for {} ({} step(s))",
                    id,
                    f.test_plan.len()
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::ListFeatures => {
            let mut archived = 0;
            for (id, feature) in &db.features {
                // The active set, which is what "the features" means once a
                // plan is old enough to have a history. `archive-status`
                // lists the rest, by the month each of them completed in.
                if db.feature_archived(id) {
                    archived += 1;
                    continue;
                }
                let deps = if feature.dependencies.is_empty() {
                    String::new()
                } else {
                    format!(" deps=[{}]", feature.dependencies.join(","))
                };
                let branch = feature
                    .branch_sha
                    .as_ref()
                    .map_or(String::new(), |s| format!(" branch={}", &s[..8]));
                let ci = if feature.ci_checks_green {
                    " CI✓"
                } else {
                    ""
                };
                println!(
                    "{} [{}] {}{}{}{}",
                    id,
                    feature.status,
                    one_line(&feature.problem),
                    branch,
                    ci,
                    deps
                );
            }
            if archived > 0 {
                println!("({} archived — forgectl archive-status)", archived);
            }
            CommandOutcome::ok()
        }

        Commands::ShowFeature { id } => {
            // Criterion 3: an archived id answers exactly as an active one
            // does. The load left its body on disk; this is the one file that
            // reads it, and it is a no-op for everything else.
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let archived_month = db
                .features
                .get(&id)
                .filter(|_| db.feature_archived(&id))
                .and_then(|f| f.archived_at)
                .map(month_label);
            match db.features.get(&id) {
                Some(f) => {
                    println!("Feature: {} ({})", f.id, f.kind);
                    println!("  Problem: {}", f.problem);
                    println!("  Branch: {}", f.branch_name);
                    println!("  Status: {}", f.status);
                    if let Some(month) = &archived_month {
                        println!("  Archived: {}", month);
                    }
                    println!("  Risk: {}/10", f.risk);
                    if let Some(ref q) = f.spec_quality {
                        println!("  Spec quality: {}", q);
                    }
                    if !f.acceptance_criteria.is_empty() {
                        println!("  Acceptance Criteria:");
                        for c in &f.acceptance_criteria {
                            println!("    - {}", c);
                        }
                    }
                    if !f.test_plan.is_empty() {
                        println!("  Test Plan:");
                        for t in &f.test_plan {
                            println!("    - {}", t);
                        }
                    }
                    println!("  Agent Handoff: {}", f.agent_handoff);
                    if !f.dependencies.is_empty() {
                        println!("  Dependencies: {}", f.dependencies.join(", "));
                    }
                    println!(
                        "  Parallel safe: {} | Parallel group: {}",
                        f.parallel_safe,
                        f.parallel_group.as_deref().unwrap_or("none")
                    );
                    if !f.expected_touchpoints.is_empty() {
                        println!("  Touchpoints: {}", f.expected_touchpoints.join(", "));
                    }
                    if !f.test_surfaces.is_empty() {
                        println!("  Test surfaces: {}", f.test_surfaces.join(", "));
                    }
                    match f.branch_sha {
                        Some(ref sha) => println!(
                            "  Branch: {} (sha={}, draft={}, mergeable={})",
                            f.branch_name,
                            &sha[..8],
                            f.draft,
                            f.mergeable
                        ),
                        None => println!("  Branch: {} (not linked)", f.branch_name),
                    }
                    println!(
                        "  CI: green={} collected={} executed={} (sha={})",
                        f.ci_checks_green,
                        f.ci_tests_collected,
                        f.ci_tests_executed,
                        f.ci_head_sha.as_deref().unwrap_or("none")
                    );
                    println!(
                        "  Review: {} (sha={})",
                        f.review_verdict,
                        f.review_head_sha.as_deref().unwrap_or("none")
                    );
                    match claim_line(&claim_state(f, now)) {
                        Some(line) => println!("  Claim: {}", line),
                        None => println!("  Claim: none"),
                    }
                    CommandOutcome::ok()
                }
                None => {
                    println!("Feature {} not found", id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::AddGroup {
            id,
            name,
            goal,
            completion,
            n_of_m,
        } => {
            // Same reason as `add-feature`: a group id is a file name too.
            if let Err(why) = forge_core::plan::schema::validate_entity_id("group", &id) {
                println!("{}", why);
                return CommandOutcome::refused();
            }
            let rule = match n_of_m {
                Some(n) => CompletionRule::NOfM(n),
                None => match completion.as_str() {
                    "all" => CompletionRule::AllChildrenDone,
                    "any" => CompletionRule::AnyChildDone,
                    other => {
                        println!("Unknown --completion '{}' (expected 'all' or 'any')", other);
                        return CommandOutcome::refused();
                    }
                },
            };
            db.add_group(Group {
                id: id.clone(),
                name,
                goal,
                archived_at: None,
                children: Vec::new(),
                depends_on: Vec::new(),
                completion: rule,
                parallelizable: true,
                serialization_reason: None,
                parallel_groups: Vec::new(),
                scout_feature_id: None,
            });
            println!("Added group {}", id);
            CommandOutcome::changed()
        }

        Commands::GroupAddFeature {
            group_id,
            feature_id,
        } => {
            if !db.features.contains_key(&feature_id) {
                println!("Feature {} not found", feature_id);
                return CommandOutcome::refused();
            }
            let child = GroupChild::Feature(feature_id.clone());
            match db.get_group_mut(&group_id) {
                Some(g) => {
                    if !g.children.contains(&child) {
                        g.children.push(child);
                    }
                    println!("Added {} to group {}", feature_id, group_id);
                    CommandOutcome::changed()
                }
                None => {
                    println!("Group {} not found", group_id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::GroupRemoveFeature {
            group_id,
            feature_id,
        } => match db.get_group_mut(&group_id) {
            Some(g) => {
                let len = g.children.len();
                g.children
                    .retain(|c| c != &GroupChild::Feature(feature_id.clone()));
                if g.children.len() == len {
                    println!("Group {} does not contain feature {}", group_id, feature_id);
                    CommandOutcome::ok()
                } else {
                    println!("Removed {} from group {}", feature_id, group_id);
                    CommandOutcome::changed()
                }
            }
            None => {
                println!("Group {} not found", group_id);
                CommandOutcome::refused()
            }
        },

        Commands::GroupAddChild {
            parent_id,
            child_id,
        } => match db.add_child_group(&parent_id, &child_id) {
            Ok(()) => {
                println!("Added {} to group {}", child_id, parent_id);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("{}", e);
                CommandOutcome::refused()
            }
        },

        Commands::GroupRemoveChild {
            parent_id,
            child_id,
        } => {
            // The parent is checked separately from the child, because the
            // two answers are different events: a group that is not there is a
            // refusal, while a child that is already not in it is the state
            // the caller asked for.
            let Some(parent) = db.groups.get(&parent_id) else {
                println!("Group {} not found", parent_id);
                return CommandOutcome::refused();
            };
            if !parent
                .children
                .contains(&GroupChild::Group(child_id.clone()))
            {
                println!("Group {} does not contain {}", parent_id, child_id);
                return CommandOutcome::ok();
            }
            db.remove_child_group(&parent_id, &child_id);
            println!("Removed {} from group {}", child_id, parent_id);
            CommandOutcome::changed()
        }

        Commands::SetGroupDepends {
            group_id,
            depends_on,
        } => {
            if !db.groups.contains_key(&depends_on) {
                println!("Group {} not found", depends_on);
                return CommandOutcome::refused();
            }
            match db.get_group_mut(&group_id) {
                Some(g) => {
                    if !g.depends_on.contains(&depends_on) {
                        g.depends_on.push(depends_on.clone());
                    }
                    println!("{} now depends on {}", group_id, depends_on);
                    CommandOutcome::changed()
                }
                None => {
                    println!("Group {} not found", group_id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::RemoveGroupDepends {
            group_id,
            depends_on,
        } => match db.get_group_mut(&group_id) {
            Some(g) => {
                let len = g.depends_on.len();
                g.depends_on.retain(|d| d != &depends_on);
                if g.depends_on.len() == len {
                    println!("{} does not depend on {}", group_id, depends_on);
                    CommandOutcome::ok()
                } else {
                    println!("Removed dependency {} from group {}", depends_on, group_id);
                    CommandOutcome::changed()
                }
            }
            None => {
                println!("Group {} not found", group_id);
                CommandOutcome::refused()
            }
        },

        Commands::SetGroupParallel { group_id, parallel } => match db.get_group_mut(&group_id) {
            Some(g) => {
                g.parallelizable = parallel;
                println!("Group {} parallelizable={}", group_id, parallel);
                CommandOutcome::changed()
            }
            None => {
                println!("Group {} not found", group_id);
                CommandOutcome::refused()
            }
        },

        Commands::SetGroupSerializationReason { group_id, reason } => {
            match db.get_group_mut(&group_id) {
                Some(g) => {
                    g.serialization_reason = reason.clone();
                    println!(
                        "{} serialization_reason={}",
                        group_id,
                        reason.as_deref().unwrap_or("none")
                    );
                    CommandOutcome::changed()
                }
                None => {
                    println!("Group {} not found", group_id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::SetGroupScoutFeature {
            group_id,
            feature_id,
        } => match db.get_group_mut(&group_id) {
            Some(g) => {
                g.scout_feature_id = feature_id.clone();
                println!(
                    "{} scout_feature={}",
                    group_id,
                    feature_id.as_deref().unwrap_or("none")
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Group {} not found", group_id);
                CommandOutcome::refused()
            }
        },

        Commands::AddParallelGroup {
            group_id,
            group_name,
            feature_ids,
        } => match db.get_group_mut(&group_id) {
            Some(g) => {
                g.parallel_groups.push(ParallelGroup {
                    name: group_name.clone(),
                    feature_ids,
                    depends_on: Vec::new(),
                });
                println!("Added group '{}' to group {}", group_name, group_id);
                CommandOutcome::changed()
            }
            None => {
                println!("Group {} not found", group_id);
                CommandOutcome::refused()
            }
        },

        Commands::RemoveParallelGroup {
            group_id,
            group_name,
        } => match db.get_group_mut(&group_id) {
            Some(g) => {
                let len = g.parallel_groups.len();
                g.parallel_groups.retain(|pg| pg.name != group_name);
                if g.parallel_groups.len() == len {
                    println!("Group {} has no parallel group '{}'", group_id, group_name);
                    CommandOutcome::ok()
                } else {
                    println!("Removed group '{}' from group {}", group_name, group_id);
                    CommandOutcome::changed()
                }
            }
            None => {
                println!("Group {} not found", group_id);
                CommandOutcome::refused()
            }
        },

        Commands::ListGroups => {
            let mut archived = 0;
            for (id, group) in &db.groups {
                // The active set, as in `list-features`. An archived group's
                // record is a stub until its file is read, so listing one here
                // would print an empty name and no children — a description of
                // a group that does not exist rather than of the one that did.
                if db.group_archived(id) {
                    archived += 1;
                    continue;
                }
                let done = db.group_complete(id);
                let blocked = !db.group_blocked(id).is_empty();
                let status = if done {
                    "DONE"
                } else if blocked {
                    "BLOCKED"
                } else {
                    "OPEN"
                };
                let deps = if group.depends_on.is_empty() {
                    String::new()
                } else {
                    format!(" deps=[{}]", group.depends_on.join(","))
                };
                println!(
                    "{} [{}] {} ({} children){}",
                    id,
                    status,
                    group.name,
                    group.children.len(),
                    deps
                );
            }
            if archived > 0 {
                println!("({} archived — forgectl archive-status)", archived);
            }
            CommandOutcome::ok()
        }

        Commands::ShowGroup { id } => {
            // Its own record, for the same reason `show-feature` reads one:
            // an archived group loads as a stub whose goal is empty and whose
            // child list is empty, and printing that would describe a group
            // nobody ever wrote.
            if let Err(why) = db.thaw_group(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            match db.groups.get(&id) {
                Some(g) => {
                    let done = db.group_complete(&id);
                    let blocked = db.group_blocked(&id);
                    let status = if done {
                        "DONE"
                    } else if !blocked.is_empty() {
                        "BLOCKED"
                    } else {
                        "OPEN"
                    };
                    println!("Group: {} ({})", g.id, g.name);
                    println!("  Goal: {}", g.goal);
                    println!("  Completion: {:?}", g.completion);
                    println!(
                        "  Status: {} | Parallelizable: {}",
                        status, g.parallelizable
                    );
                    if !blocked.is_empty() {
                        println!("  Blocked by: {}", blocked.join(", "));
                    }
                    if !g.depends_on.is_empty() {
                        println!("  Depends on: {}", g.depends_on.join(", "));
                    }
                    let parents = db.group_parents(&id);
                    println!(
                        "  Parents: {}",
                        if parents.is_empty() {
                            "none".to_string()
                        } else {
                            parents.join(", ")
                        }
                    );
                    if let Some(ref reason) = g.serialization_reason {
                        println!("  Serialization reason: {}", reason);
                    }
                    if let Some(ref sid) = g.scout_feature_id {
                        println!("  Scout feature: {}", sid);
                    }
                    println!("  Children ({}):", g.children.len());
                    for child in &g.children {
                        match child {
                            GroupChild::Feature(fid) => {
                                // An archived child is named by where it is filed
                                // rather than by its status. The status would be a
                                // guess: a record whose file has not been read is
                                // a stub that reports `merged`, because that and
                                // `wontfix` are indistinguishable to everything
                                // that asks — but they are not indistinguishable
                                // to a human reading this line.
                                let status = if db.feature_archived(fid) {
                                    db.features[fid]
                                        .archived_at
                                        .map(|at| format!("archived {}", month_label(at)))
                                        .unwrap_or_else(|| "archived".to_string())
                                } else {
                                    db.features
                                        .get(fid)
                                        .map_or("?".to_string(), |f| f.status.to_string())
                                };
                                println!("    feature {} [{}]", fid, status);
                            }
                            GroupChild::Group(gid) => {
                                let status = if db.group_complete(gid) {
                                    "DONE"
                                } else {
                                    "OPEN"
                                };
                                println!("    group {} [{}]", gid, status);
                            }
                        }
                    }
                    if !g.parallel_groups.is_empty() {
                        println!("  Parallel groups:");
                        for pg in &g.parallel_groups {
                            println!("    {}: {}", pg.name, pg.feature_ids.join(", "));
                        }
                    }
                    CommandOutcome::ok()
                }
                None => {
                    // Refused, like every other inspection handed an id the
                    // plan does not contain: this did not answer the question,
                    // because there was nothing to look at, and a script that
                    // reads `show-group <id>` to test existence got "yes" for
                    // every typo.
                    println!("Group {} not found", id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::ShowReady => {
            // Normalized through `caller_of`, as on trunk before this feature:
            // the arm takes an `Option`, and a caller that supplied none must
            // read its own claim the same way `tick` and `claim` do rather than
            // seeing every live claim as somebody else's.
            let ready = db.ready_features_for(Some(caller_of(agent)), now);
            if ready.is_empty() {
                println!("No features ready to develop.");
            } else {
                for id in &ready {
                    let f = &db.features[id];
                    println!(
                        "{} [{}] {} (risk={})",
                        id,
                        f.status,
                        one_line(&f.problem),
                        f.risk
                    );
                }
            }
            CommandOutcome::ok()
        }

        Commands::ShowPlan { json } => {
            // Same normalization as `ShowReady` above, and for the same reason.
            let caller = caller_of(agent);
            let ready = db.ready_ordered(Some(caller), now);
            let next = db.select_next(Some(caller), now);
            // Same call `select-batch` and `tick` make (max_speculative=2),
            // so the number printed here is what `select-batch` would
            // actually return right now, not an estimate of it — see
            // `wave-width-invisible`: READY NOW used to be read as if it were
            // dispatch width, and the two can differ by an order of
            // magnitude once `parallel_safe`/group/touchpoints are accounted
            // for.
            let wave = db.select_batch(Some(caller), now, 2);
            let trunk = db.effective_default_branch().to_string();
            let dirty = trunk_dirt(db).unwrap_or_default();

            // Counted over the whole map, archived records included, and that
            // costs nothing: an archived record is a stub the load built out
            // of a directory name, so `done` and `total` are the real numbers
            // without a file having been opened for any of them.
            let total = db.features.len();
            let done = db.features.values().filter(|f| f.status.is_done()).count();
            let archived = db
                .features
                .keys()
                .filter(|id| db.feature_archived(id))
                .count();
            let groups_total = db.groups.len();
            let groups_done = db.groups.keys().filter(|g| db.group_complete(g)).count();

            let roots = match ordered_root_groups(db) {
                Ok(r) => r,
                Err(e) => {
                    println!("Error: {}", e);
                    return CommandOutcome::failed();
                }
            };

            if json {
                let features: Vec<serde_json::Value> = db
                    .features
                    .iter()
                    .filter(|(id, _)| !db.feature_archived(id))
                    .map(|(id, f)| {
                        serde_json::json!({
                            "id": id,
                            "status": f.status.to_string(),
                            "risk": f.risk,
                            "problem": f.problem,
                            "depends_on": f.dependencies,
                            "ready": ready.contains(id),
                            "claimed_by": f.claimed_by,
                            "claim_state": claim_state_label(&claim_state(f, now)),
                            "claim_reclaimable": claim_state(f, now).is_reclaimable(),
                            "merge_blockers": db.check_merge_ready(id),
                        })
                    })
                    .collect();
                let groups: Vec<serde_json::Value> = db
                    .groups
                    .iter()
                    .filter(|(id, _)| !db.group_archived(id))
                    .map(|(id, g)| {
                        serde_json::json!({
                            "id": id,
                            "name": g.name,
                            "goal": g.goal,
                            "complete": db.group_complete(id),
                            "blocked_by": db.group_blocked(id),
                            "children": g.children.iter().map(|c| match c {
                                GroupChild::Feature(f) => serde_json::json!({"feature": f}),
                                GroupChild::Group(gg) => serde_json::json!({"group": gg}),
                            }).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                let out = serde_json::json!({
                    "summary": {
                        "features_total": total,
                        "features_done": done,
                        "features_archived": archived,
                        "features_ready": ready.len(),
                        "wave_width": wave.len(),
                        "groups_total": groups_total,
                        "groups_complete": groups_done,
                        "trunk": trunk,
                        "trunk_dirty_paths": dirty,
                    },
                    "next": next,
                    "ready": ready,
                    "root_group_order": roots,
                    "groups": groups,
                    "features": features,
                });
                match serde_json::to_string_pretty(&out) {
                    Ok(j) => println!("{}", j),
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        return CommandOutcome::failed();
                    }
                }
                return CommandOutcome::ok();
            }

            println!("PLAN — {} features, {} groups", total, groups_total);
            println!(
                "  {}/{} features done, {} ready now; {}/{} groups complete",
                done,
                total,
                ready.len(),
                groups_done,
                groups_total
            );
            if archived > 0 {
                println!(
                    "  {} of those are archived and are not read by this view \
                     — forgectl archive-status",
                    archived
                );
            }
            if dirty.is_empty() {
                println!("  trunk: {} (clean)", trunk);
            } else {
                println!(
                    "  trunk: {} — {} uncommitted path(s); capture them before starting work",
                    trunk,
                    dirty.len()
                );
            }

            println!();
            match &next {
                Some(id) => {
                    let f = &db.features[id];
                    println!("NEXT");
                    println!("  {} (risk {})", id, f.risk);
                    println!("  {}", truncate_problem(&f.problem, 300));
                    if let Some(pos) = db.group_position(id) {
                        println!("  {}", pos);
                    }
                }
                None => {
                    println!("NEXT");
                    println!("  Nothing is ready. Run `forgectl idle-work` to see what would unblock the plan.");
                }
            }

            if !ready.is_empty() {
                println!();
                // "wave of M" is `select-batch`'s actual return length right
                // now (`Database::select_batch`, same max_speculative=2), not
                // an estimate — ready-count and dispatch-width are different
                // facts, and reporting only the first is what let an operator
                // read "10 ready now" as ten-wide parallelism when
                // `select-batch` could return exactly one.
                println!(
                    "READY NOW ({} ready, wave of {}), in pick order",
                    ready.len(),
                    wave.len()
                );
                // When the wave narrows to one despite more being ready, name
                // the dominant cause here too — this is the view an operator
                // reads first, and it should not need a second command
                // (`select-batch --explain`) just to learn why.
                if wave.len() == 1 && ready.len() > 1 {
                    let explanation = db.select_batch_explain(Some(caller), now, 2);
                    let ready_set: HashSet<&str> = ready.iter().map(|s| s.as_str()).collect();
                    let relevant: Vec<ExplainedSkip> = explanation
                        .skipped
                        .into_iter()
                        .filter(|s| ready_set.contains(s.feature_id.as_str()))
                        .collect();
                    if let Some((cause, count)) = dominant_skip_cause(&relevant) {
                        println!(
                            "  most ({}) are {} — see `forgectl select-batch --explain`",
                            count, cause
                        );
                    }
                }
                // The forge's own ordering, not a re-derivation of it. Walking
                // the group tree looked equivalent and was not: it knew nothing
                // about bumps, so the instant anything was bumped this list
                // disagreed with what select-next would hand out — the exact
                // failure it exists to prevent.
                for id in &ready {
                    let f = &db.features[id];
                    let mark = if f.bumped_now { "  (bumped)" } else { "" };
                    println!("  {} [{}] risk={}{}", id, f.status, f.risk, mark);
                }
            }

            println!();
            println!("THE PLAN");
            for (i, gid) in roots.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                print_group_tree(db, gid, 1, now);
            }
            // Printed as part of the plan rather than left out of it. These
            // features are otherwise nameable in this view only through READY
            // NOW, which filters out anything another caller holds — so a
            // claimed ungrouped feature appeared in no section at all, and the
            // one view an agent is told to read first could not tell it that
            // somebody was already working the feature it was about to start.
            let loose = ungrouped_features(db);
            if !loose.is_empty() {
                println!();
                println!(
                    "  UNGROUPED ({}) \u{2014} in no group, so they sort after everything planned",
                    loose.len()
                );
                for fid in &loose {
                    let f = &db.features[*fid];
                    println!("    {}", plan_feature_line(db, fid, f, true, now));
                }
            }
            println!();
            println!("  \u{2713}=done  \u{2192}=ready  \u{b7}=waiting");

            println!();
            println!("HOW TO WORK THIS");
            println!("  1. forgectl select-next --claim      pick and claim the next feature");
            println!("     forgectl claim <id>               ...or claim one you picked yourself; forgectl release-claim <id> gives it back");
            println!(
                "  2. forgectl show-feature <id>        read its criteria, test plan and handoff"
            );
            println!("  3. forgectl ensure-worktree <id>     get a worktree on its branch");
            println!("  4. ...implement, with tests...");
            println!("  5. forgectl sync-all <id>            record what git and CI actually say");
            println!("  6. forgectl check-merge-ready <id>   list anything still blocking");
            println!("  7. forgectl merge-feature <id>       merge (it pushes trunk itself)");
            println!();
            println!("  A feature is done when its acceptance criteria are met and its test plan passes.");
            println!("  Status is derived from git and CI — never hand-set it; set-status takes only wontfix.");
            println!("  There are no pull requests and no GitHub issues here; this plan is the source of truth.");
            println!();
            // Every command name in this block, and the family it is filed
            // under, comes off the gate's own declaration; only the sentences
            // around them are written by hand. The two lines this replaced
            // were written out here in full, and they said reshaping the DAG
            // "(dependencies, groups, bump)" needed `replan` — while
            // `group-add-feature` was, and is, gated on `plan`. AGENTS.md
            // opens by telling every agent to run show-plan before anything
            // else, which makes this the most-read description of the
            // boundary in the tool.
            for line in capability_footer() {
                println!("{}", line);
            }
            CommandOutcome::ok()
        }

        Commands::ShowWaterfall => {
            let roots = match ordered_root_groups(db) {
                Ok(r) => r,
                Err(e) => {
                    println!("Error: {}", e);
                    return CommandOutcome::failed();
                }
            };
            for (i, gid) in roots.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                print_group_tree(db, gid, 0, now);
            }
            println!();
            println!("Legend: \u{2713}=done  \u{2192}=ready  \u{b7}=waiting");
            CommandOutcome::ok()
        }

        Commands::CheckMergeReady { id } => {
            // An id the plan does not hold is refused rather than answered:
            // `check_merge_ready` would report it as the blocking reason
            // `feature-not-found`, which reads exactly like a real verdict
            // about a real feature, and a typo would then be indistinguishable
            // from a branch with no commits on it.
            if !db.features.contains_key(&id) {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            }
            let reasons = db.check_merge_ready(&id);
            if reasons.is_empty() {
                println!("{}: READY to merge", id);
            } else {
                println!("{}: NOT ready — {}", id, reasons.join(", "));
            }
            // Exit 0 for both answers, deliberately, and this is a contract
            // rather than an oversight: the command's job is to answer, and
            // "not ready" is the answer working. `/forgectl:done` runs it as
            // step 3 of a checklist and the operator's own loop runs it before
            // deciding whether to merge; either would break if the answer they
            // ask for arrived as a failure. `merge-feature` is the command
            // that refuses, because it is the command that was asked to do
            // something.
            CommandOutcome::ok()
        }

        Commands::CheckGroupComplete { id } => {
            // As in `check-merge-ready`: an unknown group is not "incomplete",
            // it is a question with nothing to ask about. `group_complete`
            // answers `false` for one, which would print an empty open-list
            // and read as a real verdict.
            if !db.groups.contains_key(&id) {
                println!("Group {} not found", id);
                return CommandOutcome::refused();
            }
            if db.group_complete(&id) {
                println!("{}: COMPLETE", id);
            } else {
                let incomplete: Vec<String> = db
                    .groups
                    .get(&id)
                    .map(|g| {
                        g.children
                            .iter()
                            .filter(|c| match c {
                                GroupChild::Feature(fid) => db
                                    .features
                                    .get(fid.as_str())
                                    .is_some_and(|f| !f.status.is_done()),
                                GroupChild::Group(gid) => !db.group_complete(gid),
                            })
                            .map(|c| match c {
                                GroupChild::Feature(fid) => fid.clone(),
                                GroupChild::Group(gid) => gid.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                println!("{}: INCOMPLETE — open: {}", id, incomplete.join(", "));
            }
            CommandOutcome::ok()
        }

        Commands::ArchiveStatus { month, json } => {
            let index = db.archive_index();
            let active_features = db
                .features
                .keys()
                .filter(|id| !db.feature_archived(id))
                .count();
            let active_groups = db.groups.keys().filter(|id| !db.group_archived(id)).count();

            if let Some(wanted) = &month {
                let Some(key) = schema::month_key(wanted) else {
                    println!("'{}' is not a month; write it as YYYY-MM.", wanted);
                    return CommandOutcome::refused();
                };
                let empty = forge_core::ArchiveMonth::default();
                let held = index.get(&key).unwrap_or(&empty);
                if json {
                    return print_json(&serde_json::json!({
                        "month": wanted,
                        "features": held.features,
                        "groups": held.groups,
                    }));
                }
                println!(
                    "{} — {} feature(s), {} group(s)",
                    wanted,
                    held.features.len(),
                    held.groups.len()
                );
                if !held.features.is_empty() {
                    println!("  features:");
                    for id in &held.features {
                        println!("    {}", id);
                    }
                }
                if !held.groups.is_empty() {
                    println!("  groups:");
                    for id in &held.groups {
                        println!("    {}", id);
                    }
                }
                return CommandOutcome::ok();
            }

            let features: usize = index.values().map(|m| m.features.len()).sum();
            let groups: usize = index.values().map(|m| m.groups.len()).sum();

            if json {
                // Newest first here too, so the reading and the machine views
                // do not disagree about what "the last month" is.
                let months: Vec<serde_json::Value> = index
                    .iter()
                    .rev()
                    .map(|(key, held)| {
                        serde_json::json!({
                            "month": schema::month_label(*key),
                            "features": held.features.len(),
                            "groups": held.groups.len(),
                        })
                    })
                    .collect();
                return print_json(&serde_json::json!({
                    "months": months,
                    "totals": {
                        "features": features,
                        "groups": groups,
                        "months": index.len(),
                    },
                    "active": {
                        "features": active_features,
                        "groups": active_groups,
                    },
                }));
            }

            if index.is_empty() {
                println!("Nothing is archived yet.");
            } else {
                for (key, held) in index.iter().rev() {
                    println!(
                        "  {}   {:>4} features   {:>3} groups",
                        schema::month_label(*key),
                        held.features.len(),
                        held.groups.len()
                    );
                }
                println!(
                    "  total     {:>4} features   {:>3} groups   across {} month(s)",
                    features,
                    groups,
                    index.len()
                );
                println!("  forgectl archive-status --month <YYYY-MM> lists one month by id.");
            }
            println!();
            println!(
                "Active: {} feature(s), {} group(s) — this is what every invocation \
                 actually reads.",
                active_features, active_groups
            );
            CommandOutcome::ok()
        }

        Commands::Ci { command } => run_ci_command(db, command, now),

        Commands::Node { command } => run_node_command(db.config(), command, now),

        Commands::PeerStatus => run_peer_status(db.config()),

        Commands::CiEnqueue {
            sha,
            step,
            workflow,
            image,
            repo,
            peer_repos,
            json,
        } => run_ci_enqueue(
            db.config(),
            &CiEnqueueArgs {
                sha,
                step,
                workflow,
                image,
                repo,
                peer_repos,
                json,
            },
            now,
        ),

        Commands::CiWorker {
            peers,
            slots,
            repo,
            ack_timeout_secs,
            lease_secs,
            log_root,
            work_root,
            slot_dir,
            json,
        } => run_ci_worker(
            db.config(),
            &CiWorkerArgs {
                peers,
                slots,
                repo,
                ack_timeout_secs,
                lease_secs,
                log_root,
                work_root,
                slot_dir,
                json,
            },
            now,
        ),

        // Reachable only from `forgectl shell`, where a store is already open —
        // `run()` answers this command before the store is loaded, which is
        // where every other caller lands. It still reads nothing off `db` but
        // the node config, and the `--db` refusal above cannot fire here
        // because a shell session's store was named before the prompt existed.
        Commands::CiExec {
            sha,
            step,
            image,
            repo,
            slots,
            log_root,
            work_root,
            slot_dir,
            json,
        } => run_ci_exec(
            db.config(),
            &CiExecArgs {
                sha,
                step,
                image,
                repo,
                slots,
                log_root,
                work_root,
                slot_dir,
                json,
            },
            false,
            now,
        ),

        Commands::Export => {
            // Everything, history included. An export that quietly dropped
            // what shipped would make `export | import` a way to lose the
            // archive rather than a way to move it between machines — and it
            // is the completion dates it carries that let a restore into a
            // fresh store file each record under the month it really shipped
            // in instead of collapsing all of them onto one fallback.
            if let Err(why) = db.thaw_all() {
                eprintln!("Failed to export: {}", why);
                return CommandOutcome::failed();
            }
            let envelope = serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &*db });
            match serde_json::to_string_pretty(&envelope) {
                Ok(json) => println!("{}", json),
                Err(e) => {
                    // `forgectl export > backup.json` has already created the file
                    // by the time this runs, so the only thing separating a
                    // truncated export from a good one is this status.
                    eprintln!("Failed to export: {}", e);
                    return CommandOutcome::failed();
                }
            }
            CommandOutcome::ok()
        }

        Commands::Import { path, force } => {
            // Nothing off the command line reaches this: `run()` answers
            // `import` before the store is loaded, precisely because a store
            // this binary cannot read is the case `import` exists to recover.
            // What reaches it is the word typed at an `forgectl shell` prompt,
            // where the arm used to be
            // `unreachable!("import is handled by run()")` — a panic that
            // ended the session and everything in it that was not on disk yet.
            let store = resolve_db_path(db.config());
            let Some(path) = path else {
                // With no file named, `import` reads the export from stdin —
                // and in a session stdin is where the *next command* comes
                // from, so this would swallow the rest of the script and then
                // reject it as malformed JSON. The command line is where that
                // shape works, and it is still there.
                println!(
                    "Error: import with no file reads the export from stdin, and here stdin \
                     is the command stream."
                );
                println!(
                    "Name the file — `import <path>` — or leave the shell and run \
                     `forgectl import < backup.json`."
                );
                return CommandOutcome::refused();
            };
            match import_from(&store, Some(path.as_path()), force) {
                Ok(msg) => {
                    println!("{}", msg);
                    // The session is still holding the plan the import just
                    // replaced, and the store baseline it was loaded against.
                    // Leaving it there would let the next mutating command
                    // save the pre-import plan straight back over the restored
                    // one — the exact loss `import` is run to undo.
                    match Database::load_with_config(&store, db.config().clone()) {
                        Ok(fresh) => {
                            *db = fresh;
                            CommandOutcome::ok()
                        }
                        Err(e) => {
                            println!("Imported, but re-reading {} failed: {}", store.display(), e);
                            println!(
                                "Leave this session without changing anything: it still holds \
                                 the plan from before the import, and saving it would overwrite \
                                 what was just restored."
                            );
                            CommandOutcome::failed()
                        }
                    }
                }
                // Failure, not refusal — a code nothing reads today. `run()`
                // answers `import` before dispatch, so the shell is this
                // arm's only caller, and `run_shell` looks at `is_dirty()`
                // and never at the code: a session that typed a refused
                // `import` exits on what it did or did not manage to save.
                // The value is picked to match what `run_import` exits with
                // for the same error (1), so the number is already right for
                // whatever second caller reaches this arm.
                Err(e) => {
                    println!("Error: {}", e);
                    CommandOutcome::failed()
                }
            }
        }

        Commands::Shell => {
            // `run()` never reaches this: it starts the session itself, ahead
            // of dispatch, because `run_shell` needs the store path and the
            // granted set that only `run()` is holding. What does reach it is
            // the word `shell` typed at a shell prompt, and a session nested
            // inside a session would read the outer one's stdin and owe an
            // exit code the outer one has nowhere to report.
            println!("Already in a shell session.");
            CommandOutcome::refused()
        }

        // --- Tier 1: Local sync ---
        Commands::SyncBranch { id } => match forge_workflow::sync_branch(db, &id) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::failed()
            }
        },

        Commands::RunCi { id } => match forge_workflow::run_ci(db, &id) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::failed()
            }
        },

        Commands::SyncReview { id } => match forge_workflow::sync_review(db, &id) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::failed()
            }
        },

        // Both of these report a gate that could not run the way their
        // single-gate siblings above do. They used to flatten every `Err` into
        // an ordinary line of output and exit 0, and `workctl` reads this
        // command's *status* to decide whether a feature's state is fresh
        // enough to merge on — so the guard that refuses to merge on a state
        // that would not refresh could never fire. A gate that ran and said
        // "no" is still exit 0: that is the answer, and it is on the feature.
        Commands::SyncAll { id } => {
            let report = forge_workflow::sync_all_feature(db, &id);
            for msg in &report.messages {
                println!("{}", msg);
            }
            if report.every_gate_ran() {
                CommandOutcome::changed()
            } else {
                CommandOutcome::failed().and_changed()
            }
        }

        Commands::SyncAllFeatures => {
            let ids: Vec<String> = db
                .features
                .keys()
                .filter(|id| !db.features[*id].status.is_done())
                .cloned()
                .collect();
            let mut all_ran = true;
            for id in &ids {
                let report = forge_workflow::sync_all_feature(db, id);
                for msg in &report.messages {
                    println!("{}", msg);
                }
                all_ran &= report.every_gate_ran();
            }
            if all_ran {
                CommandOutcome::changed()
            } else {
                CommandOutcome::failed().and_changed()
            }
        }

        // --- Worktree lifecycle ---
        Commands::EnsureWorktree { id, allow_dirty } => {
            if refuse_on_dirty_trunk(db, allow_dirty, "ensure-worktree") {
                return CommandOutcome::refused();
            }
            // A stub's branch name is the empty string, and git rejects that
            // with a message about creating a worktree rather than about the
            // record never having been read. Ask for the record.
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let f = match db.features.get(&id) {
                Some(f) => f.clone(),
                None => {
                    println!("Feature {} not found", id);
                    return CommandOutcome::refused();
                }
            };
            let wt_path = format!("../wt-{}", id);
            let existing = forge_git::git_worktree_list();
            if existing.iter().any(|(_, b)| b == &f.branch_name) {
                // Exit 0: the command is `ensure`, and the state it exists to
                // ensure holds. `workctl`'s own `ensure_worktree` runs this and
                // then `find-worktree`, and treats a non-zero status here as a
                // hard error — a feature whose worktree already existed would
                // stop being workable the moment this became a refusal.
                println!(
                    "{}: worktree already exists for branch '{}'",
                    id, f.branch_name
                );
                return CommandOutcome::ok();
            }
            let trunk = db.effective_default_branch();
            if forge_git::git_branch_exists(&f.branch_name) {
                if !forge_git::git_worktree_create(&wt_path, &f.branch_name, trunk) {
                    println!("{}: failed to create worktree", id);
                    return CommandOutcome::failed();
                }
            } else {
                if !forge_git::git_worktree_create(&wt_path, &f.branch_name, trunk) {
                    println!("{}: failed to create worktree + branch", id);
                    return CommandOutcome::failed();
                }
            }
            println!("{}: worktree created at {}", id, wt_path);
            CommandOutcome::changed()
        }

        Commands::FindWorktree { id } => {
            // As in `ensure-worktree`: a stub has no branch name, and
            // `git_worktree_list` filters empty branch names out, so an
            // archived id would always be answered "no worktree found"
            // whatever the truth.
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let f = match db.features.get(&id) {
                Some(f) => f,
                None => {
                    println!("Feature {} not found", id);
                    return CommandOutcome::refused();
                }
            };
            let worktrees = forge_git::git_worktree_list();
            match worktrees.iter().find(|(_, b)| b == &f.branch_name) {
                Some((path, _)) => println!("{}: {}", id, path),
                None => println!("{}: no worktree found", id),
            }
            CommandOutcome::ok()
        }

        Commands::CleanupWorktrees => {
            // The whole archive, and it is the point of the command rather
            // than an indulgence: a worktree is cleaned up when its feature is
            // *done*, so every feature this arm exists to act on is an
            // archived one, and the match is made on a branch name a stub does
            // not carry. Without this, every merged feature's worktree reads
            // as an orphan and is never removed.
            if let Err(why) = db.thaw_all() {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let worktrees = forge_git::git_worktree_list();
            let mut cleaned = 0;
            for (path, branch) in &worktrees {
                let feature_id = db
                    .features
                    .iter()
                    .find(|(_, f)| &f.branch_name == branch)
                    .map(|(id, _)| id.clone());
                match feature_id {
                    Some(fid) => {
                        if db.features[&fid].status.is_done()
                            && forge_git::git_worktree_remove(path)
                        {
                            println!("Removed worktree for {} ({})", fid, path);
                            cleaned += 1;
                        }
                    }
                    None => {
                        println!("Orphan worktree: {} (branch '{}')", path, branch);
                    }
                }
            }
            forge_git::git_worktree_prune();
            println!("Cleaned {} worktrees", cleaned);
            CommandOutcome::ok()
        }

        Commands::WorktreeStatus => {
            // Same reason as `cleanup-worktrees`: the id beside each worktree
            // is found by its branch name, which a stub does not have.
            if let Err(why) = db.thaw_all() {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let worktrees = forge_git::git_worktree_list();
            if worktrees.is_empty() {
                println!("No feature worktrees.");
                return CommandOutcome::ok();
            }
            for (path, branch) in &worktrees {
                let feature_id = db
                    .features
                    .iter()
                    .find(|(_, f)| &f.branch_name == branch)
                    .map(|(id, _)| id.as_str())
                    .unwrap_or("?");
                let clean = forge_git::run("git", &["-C", path, "status", "--porcelain"])
                    .stdout
                    .is_empty();
                let head = forge_git::run("git", &["-C", path, "rev-parse", "--short", "HEAD"])
                    .stdout
                    .trim()
                    .to_string();
                let detached = forge_git::run("git", &["-C", path, "symbolic-ref", "HEAD"])
                    .stdout
                    .is_empty();
                let status = if detached {
                    "DETACHED"
                } else if clean {
                    "clean"
                } else {
                    "dirty"
                };
                println!(
                    "  {} [{}] branch={} head={} {} {}",
                    path,
                    feature_id,
                    branch,
                    head,
                    status,
                    worktree_claim_note(db, feature_id, now)
                );
            }
            CommandOutcome::ok()
        }

        // --- Tier 2: Selection ---
        Commands::CheckClean => {
            // Same report tree-status computes, rendered the way check-clean
            // has always rendered it. A second copy of "is trunk dirty" is
            // exactly the duplication that let the Stop hook drift.
            let report = tree_report(db);
            // Before the dirty list, because an empty one means two different
            // things. `tree_report` returns no dirty paths both when the trunk
            // really is clean and when it never looked — outside a repository,
            // inside a linked worktree, or on a branch that is not the trunk —
            // and this arm used to answer "<trunk> is clean." to all four. A
            // command answering confidently about a question it never asked is
            // the failure this whole table exists to close, and `tree-status`
            // has always said 128 for exactly these three.
            if let Some(reason) = &report.not_applicable {
                println!("not applicable: {}", reason.explain());
                return CommandOutcome::with_code(EXIT_NOT_APPLICABLE);
            }
            if report.dirty.is_empty() {
                println!("{} is clean.", report.trunk);
                return CommandOutcome::ok();
            }
            println!(
                "{} has {} uncommitted path(s):",
                report.trunk,
                report.dirty.len()
            );
            for (path, claims) in &report.dirty {
                match claims.as_slice() {
                    [] => println!("  {}", path),
                    ids => println!("  {}  (touchpoint of: {})", path, ids.join(", ")),
                }
            }
            println!("Capture them with: forgectl capture <id> [-- <paths>]");
            // Still exit 1, and still exactly 1: this predates the outcome
            // table and `claude-plugin/forgectl/scripts/trunk-clean-check.sh`
            // matches the number. Renumbering a dirty trunk to the refusal
            // code would silently unblock the Stop hook it exists to drive.
            CommandOutcome::with_code(1)
        }

        Commands::TreeStatus { porcelain, json } => {
            print_tree_report(&tree_report(db), porcelain, json)
        }

        Commands::SelectNext { allow_dirty, claim } => {
            if refuse_on_dirty_trunk(db, allow_dirty, "select-next") {
                return CommandOutcome::refused();
            }
            let caller = caller_of(agent);
            let selected = db.select_next(Some(caller), now);
            match &selected {
                Some(id) => {
                    let f = &db.features[id];
                    println!(
                        "Next: {} [{}] {} (risk={})",
                        id,
                        f.status,
                        one_line(&f.problem),
                        f.risk
                    );
                    if let Some(pos) = db.group_position(id) {
                        println!("  {}", pos);
                    }
                }
                None => println!("No features ready to develop."),
            }
            match selected {
                Some(id) if claim => {
                    let displaced = claim_feature(db, &id, caller, now);
                    print_claim_taken(&id, caller, displaced);
                    CommandOutcome::changed()
                }
                _ => CommandOutcome::ok(),
            }
        }

        Commands::SelectBatch {
            max_speculative,
            allow_dirty,
            claim,
            explain,
        } => {
            if refuse_on_dirty_trunk(db, allow_dirty, "select-batch") {
                return CommandOutcome::refused();
            }
            let caller = caller_of(agent);
            let selection = db.select_batch_with_skips(Some(caller), now, max_speculative);
            let batch = selection.picks;
            if batch.is_empty() {
                println!("No features ready to develop.");
                return CommandOutcome::ok();
            }
            for (i, id) in batch.iter().enumerate() {
                let f = &db.features[id];
                let label = if i == 0 { "PRIMARY" } else { "SPEC" };
                println!(
                    "  {} {} [{}] {} (risk={})",
                    label,
                    id,
                    f.status,
                    one_line(&f.problem),
                    f.risk
                );
            }
            // A wave that came back narrow says why. Silence here is what let
            // two features that both edit src/lib.rs be proposed together.
            for skip in &selection.skipped {
                println!("  SKIP {}", skip);
            }
            if explain {
                // The full accounting: every ready candidate the wave left
                // out, not only the touchpoint-tested ones printed above.
                // `select_batch_explain` reuses `select_batch_with_skips` and
                // the selectors' own predicates rather than re-deriving any
                // of this — see its doc comment in `dag.rs`.
                let explanation = db.select_batch_explain(Some(caller), now, max_speculative);
                if explanation.skipped.is_empty() {
                    println!("EXPLAIN: nothing else was ready.");
                } else {
                    println!("EXPLAIN");
                    for skip in &explanation.skipped {
                        println!("  {}", skip);
                    }
                }
            } else {
                // When the wave narrowed all the way to one and more than one
                // feature was actually ready, name the single most common
                // cause in one line. `--explain` gives the full breakdown;
                // this gives the one thing worth knowing without it.
                let ready = db.ready_ordered(Some(caller), now);
                if batch.len() == 1 && ready.len() > 1 {
                    let explanation = db.select_batch_explain(Some(caller), now, max_speculative);
                    let ready_set: HashSet<&str> = ready.iter().map(|s| s.as_str()).collect();
                    let relevant: Vec<ExplainedSkip> = explanation
                        .skipped
                        .into_iter()
                        .filter(|s| ready_set.contains(s.feature_id.as_str()))
                        .collect();
                    if let Some((cause, count)) = dominant_skip_cause(&relevant) {
                        println!(
                            "  Wave is 1 of {} ready: most ({}) are {} — see --explain.",
                            ready.len(),
                            count,
                            cause
                        );
                    }
                }
            }
            // Only the primary is claimed: the speculative picks stay open
            // for whoever actually runs select-next/select-batch on them —
            // claiming every candidate here would lock out the very
            // parallelism speculative selection exists for.
            match batch.first() {
                Some(id) if claim => {
                    let displaced = claim_feature(db, id, caller, now);
                    print_claim_taken(id, caller, displaced);
                    CommandOutcome::changed()
                }
                _ => CommandOutcome::ok(),
            }
        }

        Commands::Claim { id } => {
            let caller = caller_of(agent);
            // Read the record before judging it. An archived feature loads as
            // a stub whose status is hardcoded `merged`
            // (`Feature::archived_stub`), so refusing off the stub told the
            // caller a `wontfix` feature was "merged" — a status nobody had
            // read. `show-feature` thaws first for the same reason.
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let Some(f) = db.features.get(&id) else {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            };
            // Merged and wontfix work is refused rather than stamped. A claim
            // on a finished feature is the state `stale-claim-visibility` went
            // to the trouble of clearing on merge — 22 dead claims read live
            // because of it — and a command that could put one back would
            // reopen that hole from the other end.
            if f.status.is_done() {
                println!("{} is {} — finished work cannot be claimed.", id, f.status);
                return CommandOutcome::refused();
            }
            let state = claim_state(f, now);
            if let ClaimState::Held { by, .. } = &state {
                if by != caller {
                    print_live_claim(&id, &state);
                    // Both ways out are named because they are genuinely
                    // different situations: a session still running should be
                    // waited for, and one that is gone should say so by
                    // releasing. Guessing which it is from a bare refusal is
                    // what sent the operator to the sidecar with an editor.
                    println!(
                        "Refusing to claim it for {}. Wait for the lease to lapse, or have {} run `forgectl release-claim {}`.",
                        caller, by, id
                    );
                    // Both sides generated their own name: this is the shape a
                    // single unnamed user hits running two commands in a row,
                    // not necessarily two people. Say so, because `by` cannot
                    // be told apart from "yourself, a minute ago" without a
                    // name on at least one side.
                    if is_generated_name(caller) && is_generated_name(by) {
                        println!(
                            "  Both ids are generated names, unique to a process rather than a person: if {} is you a moment ago, set FORGECTL_AGENT (or a global agent_name) so this doesn't recur.",
                            by
                        );
                    }
                    return CommandOutcome::refused();
                }
            }
            let displaced = claim_feature(db, &id, caller, now);
            print_claim_taken(&id, caller, displaced);
            CommandOutcome::changed()
        }

        Commands::ReleaseClaim { id, force } => {
            let caller = caller_of(agent);
            // Same reason as `claim` above: the closing line names the
            // feature's status, and a stub's status is a placeholder rather
            // than a fact. Doing it here also means a record too damaged to
            // read is refused by the store's own diagnostic instead of
            // failing later, deeper in.
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let Some(f) = db.features.get(&id) else {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            };
            let state = claim_state(f, now);
            match &state {
                // Exit 0, not a refusal, and on purpose: releasing what nobody
                // holds is the state the caller asked for. A session-end hook
                // that runs this after the lease has already lapsed must not
                // fail for having been beaten to it.
                ClaimState::Unclaimed => {
                    println!("{} is not claimed \u{2014} nothing to release.", id);
                    return CommandOutcome::ok();
                }
                // Only a *live* claim held by someone else is protected. An
                // expired one blocks nobody — `select-next` has always handed
                // those out — so refusing to tidy one away would be guarding
                // a lock that is not there.
                ClaimState::Held { by, .. } if by != caller && !force => {
                    print_live_claim(&id, &state);
                    println!(
                        "Refusing: {} is not the holder. Releasing a live claim out from under the session holding it is how two agents end up in one feature; re-run with --force only if you know that session is gone.",
                        caller
                    );
                    // Same shape as the claim refusal above: a lone unnamed
                    // caller cannot release its own earlier claim, because
                    // each process minted a distinct `anon-…` name. `by` here
                    // is that earlier claim's holder, so if `by` was this same
                    // caller a moment ago, `--force` is not a workaround for a
                    // stuck peer — it is the ordinary way an unnamed user gets
                    // their own claim back.
                    if is_generated_name(caller) && is_generated_name(by) {
                        println!(
                            "  Both ids are generated names, unique to a process rather than a person: if {} is you a moment ago, --force is expected here, and setting FORGECTL_AGENT (or a global agent_name) avoids needing it next time.",
                            by
                        );
                    }
                    return CommandOutcome::refused();
                }
                _ => {}
            }
            let holder = state
                .holder()
                .expect("the unclaimed arm returned a few lines above")
                .to_string();
            let forced = matches!(&state, ClaimState::Held { by, .. } if by != caller);
            // Refused, not unwrapped. Finding the record with
            // `db.features.get` above is not proof that `get_feature_mut` can
            // hand it over: the first is satisfied by an archive stub, while
            // the second reads the file behind it and answers `None` when that
            // read fails. Unwrapping here turned a damaged archived record
            // into a panic and exit 101, moments after the store had promised
            // that only the commands needing that one record are refused.
            let Some(f) = db.get_feature_mut(&id) else {
                println!("Refusing to release {}: its record could not be read.", id);
                return CommandOutcome::refused();
            };
            forge_core::release_claim(f);
            let status = db.features[&id].status;
            println!("Released the claim {} held on {}.", holder, id);
            if forced {
                println!("  Forced past a lease that had not run out.");
            }
            // Said out loud because the two facts are easy to conflate: giving
            // up the claim is not giving up the work, and a feature that got
            // as far as `coded` still reads `coded` afterwards. Rewinding it
            // here would destroy the only record of how far the work got.
            //
            // Finished work is the exception, and it gets the opposite
            // sentence: `claim` refuses a merged or wontfix feature outright,
            // so telling the caller it is "selectable by anyone" would
            // promise what the sibling command immediately denies. Releasing
            // one is still worth doing — it is how the dead claims left on
            // already-merged features get tidied away.
            if status.is_done() {
                println!(
                    "  Status is unchanged at {}; the work is finished, so nobody can claim it again.",
                    status
                );
            } else {
                println!(
                    "  Status is unchanged at {}; it is now selectable by anyone.",
                    status
                );
            }
            CommandOutcome::changed()
        }

        Commands::PlanPosition { id } => {
            // A feature's group is found by scanning every group's children
            // for a reference to it, and a stub group's children are empty —
            // so the group tree has to be real before the question can be
            // asked at all. Groups are bounded by the plan's shape, not by its
            // age, which is why this is affordable and reading every archived
            // feature would not be.
            db.thaw_groups();
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            if !db.features.contains_key(&id) {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            }
            match db.group_position(&id) {
                Some(pos) => {
                    println!("{}: {}", id, pos);
                    CommandOutcome::ok()
                }
                None => {
                    // A real feature that no group holds. That is an answer,
                    // so it is exit 0; only the unknown id above is a refusal.
                    println!("{}: not in any group", id);
                    CommandOutcome::ok()
                }
            }
        }

        Commands::StatusSummary => {
            let total = db.features.len();
            let done = db.features.values().filter(|f| f.status.is_done()).count();
            let ready = db.ready_features().len();
            let total_groups = db.groups.len();
            let complete_groups = db.groups.keys().filter(|id| db.group_complete(id)).count();

            println!("Features: {}/{} done, {} ready", done, total, ready);
            // A single tally, not "phases" and "releases" separately: those
            // were the same AllChildrenDone check at two fixed levels, and
            // group_complete now answers it recursively at any depth.
            println!("Groups: {}/{} complete", complete_groups, total_groups);
            // A dashboard that reports a tidy plan while real work sits
            // unsaved is worse than one that says nothing.
            if let Some(dirt) = trunk_dirt(db) {
                if !dirt.is_empty() {
                    println!(
                        "Trunk: {} uncommitted path(s) — forgectl check-clean",
                        dirt.len()
                    );
                }
            }

            let by_status = |s: FeatureStatus| -> usize {
                db.features.values().filter(|f| f.status == s).count()
            };
            println!(
                "  proposed: {}  specced: {}  in-progress: {}  coded: {}  qa: {}",
                by_status(FeatureStatus::Proposed),
                by_status(FeatureStatus::Specced),
                by_status(FeatureStatus::InProgress),
                by_status(FeatureStatus::Coded),
                by_status(FeatureStatus::Qa)
            );
            CommandOutcome::ok()
        }

        // --- Tier 3: Mutation workflows ---
        Commands::MergeFeature { id, no_push } => {
            // Every way out of this arm short of an actual merge goes to
            // stderr and takes a non-zero status with it, for the reason
            // `backup` gives: the only callers of merge-feature that are not a
            // human are `workctl`'s loop and the plugin's `/forgectl:done`,
            // neither of which reads stdout for a verdict. A refusal that
            // arrived as exit 0 with the reason on stdout is precisely how a
            // correct "not ready" was being read downstream as a merge.
            let reasons = db.check_merge_ready(&id);
            if !reasons.is_empty() {
                eprintln!("{}: NOT ready — {}", id, reasons.join(", "));
                eprintln!("Run `forgectl sync-all {}` to refresh state.", id);
                return CommandOutcome::refused();
            }
            let (branch, gated_sha) = match db.features.get(&id) {
                Some(f) => (f.branch_name.clone(), f.branch_sha.clone()),
                None => {
                    eprintln!("Feature {} not found", id);
                    return CommandOutcome::refused();
                }
            };
            let trunk = db.effective_default_branch().to_string();
            let current = forge_git::git_current_branch().unwrap_or_default();
            if current != trunk {
                let r = forge_git::run("git", &["checkout", &trunk]);
                if !r.exit_ok {
                    eprintln!("Failed to checkout {}: {}", trunk, r.stderr);
                    return CommandOutcome::failed();
                }
            }
            // The re-verify half of `gate-sha-binding`: `check_merge_ready`
            // above judged `gated_sha`, but that judgement was made against
            // whatever `db` last synced, which can be older than this exact
            // moment by however long an agent loop, a claim, or a second
            // process take to reach here. Re-resolving the branch's actual
            // tip right before the merge — rather than trusting `gated_sha`
            // all the way to `git merge` — closes the window where a commit
            // pushed onto `branch` after the gate ran, and never itself
            // gated, would otherwise be merged as if it had been. This is
            // deliberately the *last* git-reading step before the merge
            // itself, not the first thing in this arm, so it covers as much
            // of the window as this command can.
            let actual_tip = forge_git::git_head_sha(&branch);
            if actual_tip != gated_sha {
                eprintln!(
                    "{}: branch '{}' moved since the gates were evaluated (gated {}, now {}) — \
                     refusing to merge a commit nothing has gated. Run `forgectl sync-all {}` \
                     and re-check.",
                    id,
                    branch,
                    gated_sha.as_deref().unwrap_or("none"),
                    actual_tip.as_deref().unwrap_or("none"),
                    id
                );
                if current != trunk {
                    let _ = forge_git::run("git", &["checkout", &current]);
                }
                return CommandOutcome::refused();
            }
            let r = forge_git::run(
                "git",
                &["merge", &branch, "--no-ff", "-m", &format!("merge: {}", id)],
            );
            if !r.exit_ok {
                eprintln!("Merge failed: {}", r.stderr);
                if current != trunk {
                    let _ = forge_git::run("git", &["checkout", &current]);
                }
                return CommandOutcome::failed();
            }
            // Record the commit just written, so merged-ness is a fact from
            // here on rather than a status someone set. The grep fallback in
            // sync_branch is a backfill for rows predating this; this is the
            // real answer going forward, and it survives a schema wipe because
            // it can be re-derived from trunk.
            let merge_sha = forge_git::git_head_sha(&trunk);
            if let Some(f) = db.features.get_mut(&id) {
                f.merge_commit = merge_sha;
                f.status = FeatureStatus::Merged;
                // The work reached trunk, so nobody holds it any more. Left
                // set, the claim outlives the feature: every merged row in
                // this plan still names the agent that took it, which is what
                // made 22 dead claims read live.
                forge_core::release_claim(f);
            }
            let _ = forge_git::run("git", &["branch", "-d", &branch]);
            println!("Merged {} ({}) into {}. Branch deleted.", id, branch, trunk);
            // A failed push must never undo or fail the merge: the merge
            // already happened locally, and that has to stay true regardless
            // of network state. This is also why the push runs after the
            // branch delete above rather than gating it.
            if no_push {
                // Silent: --no-push is an explicit request to stay local.
            } else {
                // The same push `backup` runs, so the two can never come to
                // mean different things by "push the trunk"; only the wording
                // of the outcome is this caller's own.
                match forge_git::git_push_to_origin(&trunk) {
                    forge_git::PushOutcome::Pushed => println!("pushed origin/{}", trunk),
                    forge_git::PushOutcome::NoRemote => {
                        println!("no 'origin' remote — merge stayed local")
                    }
                    forge_git::PushOutcome::Failed(err) => println!(
                        "push failed — local merge is intact; retry with forgectl backup: {}",
                        err
                    ),
                    // Unreachable through a config file, which validates
                    // 'trunk' as it loads, but reachable through --trunk and
                    // $FORGECTL_TRUNK, which do not go through that check.
                    forge_git::PushOutcome::InvalidBranch => println!(
                        "trunk '{}' is not a valid branch name — merge stayed local",
                        trunk
                    ),
                }
            }
            CommandOutcome::changed()
        }

        Commands::Backup { branch } => {
            let report = backup(db, branch);
            if report.exit_code() == 0 {
                println!("{}", report.message());
                CommandOutcome::ok()
            } else {
                // A failure goes to stderr and takes a non-zero status with
                // it: the only reason to run this command is to learn whether
                // the push landed, and a caller that has to parse stdout to
                // find out is a caller that will miss it. It is handed back
                // rather than exited on, so the same refusal inside `forgectl
                // shell` ends the command instead of the session.
                eprintln!("{}", report.message());
                CommandOutcome::with_code(report.exit_code())
            }
        }

        Commands::ValidateFeature { id } => {
            // Validation is about the record, so the record has to be here.
            // Judging an archived feature by the stub the load left in its
            // place would report a missing problem, a missing test plan and a
            // risk out of range for a feature whose file has all three — and
            // the groups too, because "not assigned to any group" is answered
            // by scanning every group's children and a stub group has none.
            db.thaw_groups();
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            // The unknown-id exception, before the issue list. `validate_feature`
            // reports "feature 'x' not found" as an ordinary issue line, so the
            // deliberate exit 0 below — right for a real feature with real
            // problems — also covered a typo, and answered it as though the
            // record had been read and found wanting.
            if !db.features.contains_key(&id) {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            }
            let issues = db.validate_feature(&id);
            if issues.is_empty() {
                println!("{}: validated OK", id);
            } else {
                for i in &issues {
                    println!("  {}: {}", id, i);
                }
            }
            // Exit 0 either way, like `check-merge-ready` and the audits: this
            // reports on a record, it does not gate anything, and
            // `/forgectl:add` and `/forgectl:spec` both run it expecting a
            // list rather than a verdict on their own success.
            CommandOutcome::ok()
        }

        // --- Priority management ---
        Commands::Bump { id } => match db.bump_to_soonest(&id) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        Commands::BumpNow { id } => match db.bump_now(&id) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        Commands::ClearBumpNow { id } => {
            db.clear_bump_now(&id);
            println!("{}: bump_now cleared", id);
            CommandOutcome::changed()
        }

        // --- Adhoc work ---
        Commands::Capture {
            id,
            message,
            push,
            dry_run,
            pathspecs,
        } => {
            let trunk = db.effective_default_branch().to_string();
            let branch = format!("feature/{}", id);

            // Every refusal below returns before anything is staged, switched
            // or written: capture runs `git add`, which makes it the most
            // destructive thing forgectl does, so a bad invocation has to be a
            // no-op rather than a partial one.
            if db.features.contains_key(&id) {
                println!("Error: feature {} already exists — pick another id", id);
                return CommandOutcome::refused();
            }
            // `-m` is both the commit subject and the new feature's problem
            // statement, so an empty one would write a blank subject and file
            // the work under a problem nothing downstream can read. Refused
            // here, with the other argument checks, because the alternative is
            // discovering it after `git add` has already run.
            let message = match message.as_deref().map(clean_problem).transpose() {
                Ok(text) => text,
                Err(why) => {
                    println!("{}", why);
                    return CommandOutcome::refused();
                }
            };
            if forge_git::git_is_linked_worktree() {
                println!(
                    "Error: this is a linked worktree, not the {} checkout.",
                    trunk
                );
                println!("  Capture commits trunk's working tree; run it from the main checkout.");
                return CommandOutcome::refused();
            }
            if let Some(op) = forge_git::git_operation_in_progress() {
                println!("Error: a {} is in progress — finish or abort it first.", op);
                println!("  Capturing now would commit its intermediate state.");
                return CommandOutcome::refused();
            }
            match forge_git::git_current_branch() {
                Some(b) if b == trunk => {}
                Some(b) => {
                    println!(
                        "Error: HEAD is on '{}', not the configured trunk '{}'.",
                        b, trunk
                    );
                    println!("  Work on a feature branch is already captured — commit it there.");
                    return CommandOutcome::refused();
                }
                None => {
                    println!(
                        "Error: HEAD is detached; capture needs to be on '{}'.",
                        trunk
                    );
                    return CommandOutcome::refused();
                }
            }
            if forge_git::git_branch_exists(&branch) {
                println!("Error: branch '{}' already exists", branch);
                return CommandOutcome::refused();
            }
            if forge_git::git_is_worktree_clean() {
                // Exit 0: nothing to capture because there is nothing wrong.
                // The pathspec case below is the opposite — the caller named
                // paths and none of them exist, which is a request that could
                // not be honoured.
                println!("Nothing to capture: {} is clean.", trunk);
                return CommandOutcome::ok();
            }

            // Ignored files never appear here — `git status --porcelain` omits
            // them. The plan store no longer needs that: it is a sibling of
            // the repo root, outside this worktree entirely, so a capture
            // structurally cannot see plan churn or commit it.
            // Ask git which paths the pathspecs actually select, rather than
            // matching them here: a prefix match gets globs, directories and
            // renames wrong, and capture would then report a different set
            // than the one it committed.
            let captured = forge_git::git_dirty_paths_for(&pathspecs);
            if captured.is_empty() {
                println!("Nothing to capture: no dirty path matches the given pathspecs.");
                return CommandOutcome::refused();
            }
            let subject = message
                .clone()
                .unwrap_or_else(|| format!("Capture in-flight work as {}", id));
            let commit_msg = format!("{}\n\nforgectl-feature: {}\n", subject, id);

            if dry_run {
                println!("Would capture onto '{}' from '{}':", branch, trunk);
                for path in &captured {
                    println!("  {}", path);
                }
                let untouched = forge_git::git_dirty_paths().len() - captured.len();
                if untouched > 0 {
                    println!("Leaving {} other dirty path(s) on {}.", untouched, trunk);
                }
                println!("Commit subject: {}", subject);
                println!("Nothing was changed.");
                return CommandOutcome::ok();
            }

            if !forge_git::git_switch_new_branch(&branch) {
                println!("Error: could not create branch '{}'", branch);
                return CommandOutcome::failed();
            }
            // From here a failure must put HEAD back on trunk, or the caller is
            // left on a branch they did not ask to be on.
            let restore = |why: &str| -> CommandOutcome {
                println!("Error: {}", why);
                if !forge_git::git_checkout(&trunk) {
                    println!(
                        "  and could not switch back to '{}' — you are on '{}'",
                        trunk, branch
                    );
                } else {
                    forge_git::git_delete_branch(&branch);
                }
                CommandOutcome::failed()
            };
            if !forge_git::git_add(&pathspecs) {
                return restore("git add failed; nothing was committed");
            }
            if !forge_git::git_commit(&commit_msg) {
                return restore("git commit failed (nothing staged?); nothing was committed");
            }
            let sha = forge_git::git_head_sha(&branch);
            if !forge_git::git_checkout(&trunk) {
                println!(
                    "Warning: committed to '{}' but could not switch back to '{}'",
                    branch, trunk
                );
            }

            if let Err(e) = db.adhoc_start(&id, &branch) {
                println!(
                    "Warning: work is committed on '{}' but the ledger rejected it: {}",
                    branch, e
                );
                return CommandOutcome::failed();
            }
            if let Some(f) = db.features.get_mut(&id) {
                f.branch_sha = sha.clone();
                f.draft = false;
                if let Some(m) = message {
                    f.problem = m;
                }
                f.expected_touchpoints = captured.clone();
            }

            println!(
                "{}: captured {} path(s) onto '{}'",
                id,
                captured.len(),
                branch
            );
            let left = forge_git::git_dirty_paths().len();
            if left > 0 {
                println!(
                    "  {} path(s) still dirty on {} — capture them separately",
                    left, trunk
                );
            }
            if let Some(sha) = sha {
                println!("  commit {}", &sha[..sha.len().min(8)]);
            }
            if push {
                // A failed push does not fail the capture, for the reason
                // `merge-feature` gives: the commit already exists on the
                // branch, and that has to stay true whatever the network did.
                // `capture` is asked to get the work off the trunk and onto a
                // branch; pushing it is the part `forgectl backup` is the retry
                // for, and backup is the command that exits 1 when a push is
                // the whole of the job.
                if forge_git::git_push(&branch) {
                    println!("  pushed to origin/{}", branch);
                } else {
                    println!("  push failed — the work is committed locally; retry with git push");
                }
            }
            CommandOutcome::changed()
        }

        Commands::AdhocStart { id, branch } => match db.adhoc_start(&id, &branch) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        Commands::AdhocStatus => {
            let adhoc: Vec<&Feature> = db.features.values().filter(|f| f.adhoc).collect();
            if adhoc.is_empty() {
                println!("No adhoc features.");
            } else {
                for f in &adhoc {
                    println!(
                        "{} [{}] {} branch={}",
                        f.id, f.status, f.problem, f.branch_name
                    );
                }
            }
            CommandOutcome::ok()
        }

        Commands::AdhocIntegrate { id, group } => match db.adhoc_integrate(&id, &group) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        // --- Tier 4: Auto loop ---
        Commands::Tick { allow_dirty } => {
            if refuse_on_dirty_trunk(db, allow_dirty, "tick") {
                return CommandOutcome::refused();
            }
            // Phase 1: Cleanup — remove worktrees for merged features
            let worktrees = forge_git::git_worktree_list();
            let mut cleaned = 0;
            for (path, branch) in &worktrees {
                let feature_id = db
                    .features
                    .iter()
                    .find(|(_, f)| &f.branch_name == branch)
                    .map(|(id, _)| id.clone());
                if let Some(fid) = feature_id {
                    if db.features[&fid].status.is_done() && forge_git::git_worktree_remove(path) {
                        cleaned += 1;
                    }
                }
            }
            if cleaned > 0 {
                forge_git::git_worktree_prune();
                println!("Cleaned {} stale worktrees.", cleaned);
            }

            // Phase 2: Sync all non-terminal features
            let ids: Vec<String> = db
                .features
                .keys()
                .filter(|id| !db.features[*id].status.is_done())
                .cloned()
                .collect();

            // Folded rather than printed and forgotten, for the reason
            // `sync-all` gives above: a tick whose gates could not run has not
            // observed the reality the rest of the tick then selects against.
            let mut synced = CommandOutcome::ok();
            if !ids.is_empty() {
                println!("Syncing {} features...", ids.len());
                for id in &ids {
                    let report = forge_workflow::sync_all_feature(db, id);
                    for msg in &report.messages {
                        println!("  {}", msg);
                    }
                    if !report.every_gate_ran() {
                        synced = synced.then(CommandOutcome::failed());
                    }
                }
            }

            // Phase 3: Select — primary + speculative. Through `caller_of`,
            // which is also what the `SelectNext`, `SelectBatch`, `Claim`,
            // `ReleaseClaim`, `ShowReady` and `ShowPlan` arms above call — grep
            // `caller_of(` for the list. An absent identity has to resolve to
            // the same string in all seven, or a feature claimed via
            // `select-next --claim` reads here as held by someone else instead
            // of the same caller resuming.
            let caller = caller_of(agent);
            let selection = db.select_batch_with_skips(Some(caller), now, 2);
            let batch = selection.picks;
            if batch.is_empty() {
                // Phase 6: Idle — suggest what to unblock
                println!("\nNo features ready to develop.");
                let open: Vec<(&String, &Feature)> = db
                    .features
                    .iter()
                    .filter(|(_, f)| !f.status.is_done())
                    .collect();
                if open.is_empty() {
                    println!("All features done.");
                } else {
                    let mut blocked_features: Vec<(&String, Vec<&String>)> = Vec::new();
                    for (id, f) in &open {
                        let missing: Vec<&String> = f
                            .dependencies
                            .iter()
                            .filter(|dep| db.features.get(*dep).is_none_or(|d| !d.status.is_done()))
                            .collect();
                        if !missing.is_empty() {
                            blocked_features.push((id, missing));
                        }
                    }
                    if !blocked_features.is_empty() {
                        println!("Blocked features:");
                        for (id, deps) in &blocked_features {
                            let names: Vec<&str> = deps.iter().map(|d| d.as_str()).collect();
                            println!("  {} waiting on: {}", id, names.join(", "));
                        }
                    }
                }
            } else {
                // Phase 4: Dispatch — report what to work on
                for (i, id) in batch.iter().enumerate() {
                    let f = &db.features[id];
                    let label = if i == 0 { "PRIMARY" } else { "SPEC" };
                    println!(
                        "\n  {} {} [{}] {} (risk={})",
                        label,
                        id,
                        f.status,
                        one_line(&f.problem),
                        f.risk
                    );
                    if let Some(pos) = db.group_position(id) {
                        println!("    {}", pos);
                    }
                    let reasons = db.check_merge_ready(id);
                    if !reasons.is_empty() {
                        println!("    merge-blocked: {}", reasons.join(", "));
                    } else {
                        println!("    READY TO MERGE");
                    }
                    db.record_select(id);
                }
                // Why the wave is as wide as it is. `select-batch` prints
                // the same lines from the same `SelectedBatch.skipped`, so the
                // two surfaces a human reads agree. They are not the only
                // callers of the selector: `workctl loop --parallel` calls
                // `Database::select_batch`, which returns `.picks` alone, so
                // that loop still narrows without saying so — see the comment
                // on its selection block. One blank line ahead of the block
                // rather than one per line: the picks above are stanzas, the
                // skips are a list.
                if !selection.skipped.is_empty() {
                    println!();
                    for skip in &selection.skipped {
                        println!("  SKIP {}", skip);
                    }
                }
                // Phase 5: Compact — agent handles commit/push
                println!("\nAgent: commit, push, then run `forgectl sync-all <id>`.");
            }
            CommandOutcome::changed().then(synced)
        }

        Commands::AutoLoop { max, allow_dirty } => {
            let mut count = 0;
            // Every tick's outcome, folded. Dropping them is what this loop
            // used to do, and it cost more than a status: a tick records
            // selections and sync results, so the loop reported "not dirty",
            // `run` skipped the save, and a bounded auto-loop threw away
            // everything all of its ticks had learned.
            let mut so_far = CommandOutcome::ok();
            loop {
                count += 1;
                if max > 0 && count > max {
                    break;
                }
                println!("=== tick {} ===", count);
                let tick = execute_command(db, Commands::Tick { allow_dirty }, agent, now_secs());
                so_far = so_far.then(tick);
                if auto_loop_stops_here(max, tick) {
                    break;
                }
                if max == 0 {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                }
            }
            so_far
        }

        Commands::RetryStalled => {
            let stalled: Vec<String> = db
                .features
                .keys()
                .filter(|id| {
                    let f = &db.features[*id];
                    !f.status.is_done() && !f.ci_checks_green && f.branch_sha.is_some()
                })
                .cloned()
                .collect();
            if stalled.is_empty() {
                println!("No stalled features.");
                return CommandOutcome::ok();
            }
            let mut outcome = CommandOutcome::changed();
            for id in &stalled {
                match forge_workflow::run_ci(db, id) {
                    Ok(msg) => println!("  {}", msg),
                    Err(e) => {
                        // The other features' results are still worth saving,
                        // so this stays dirty; what it stops doing is claiming
                        // that every stalled feature was retried.
                        eprintln!("  {} error: {}", id, e);
                        outcome = outcome.then(CommandOutcome::failed().and_changed());
                    }
                }
            }
            outcome
        }

        Commands::Remediate { id } => {
            let reasons = db.check_merge_ready(&id);
            if reasons.is_empty() {
                println!("{}: already ready", id);
                // `clear_remediation` removes the attempt counter, so this arm
                // reports a dirty database rather than a clean one. It used to
                // say "nothing to save" and the reset was thrown away with the
                // process — the same discarded-result defect as everywhere
                // else here, just pointing the other way.
                db.clear_remediation(&id);
                return CommandOutcome::changed();
            }
            let max_attempts = 3;
            let attempts = db.remediation_attempts(&id);
            if attempts >= max_attempts {
                println!(
                    "{}: max remediation attempts ({}) reached, needs human intervention",
                    id, max_attempts
                );
                return CommandOutcome::refused();
            }
            println!(
                "{}: remediation attempt {}/{}",
                id,
                attempts + 1,
                max_attempts
            );
            for reason in &reasons {
                match *reason {
                    "checks-not-green" => {
                        println!("  re-running CI...");
                        if let Ok(msg) = forge_workflow::run_ci(db, &id) {
                            println!("    {}", msg);
                        }
                    }
                    "review-stale" | "review-fail" => {
                        println!("  re-running review...");
                        if let Ok(msg) = forge_workflow::sync_review(db, &id) {
                            println!("    {}", msg);
                        }
                    }
                    "branch-not-mergeable" | "branch-behind" => {
                        println!("  attempting rebase...");
                        let f = match db.features.get(&id) {
                            Some(f) => f,
                            None => continue,
                        };
                        let branch = f.branch_name.clone();
                        let trunk = db.effective_default_branch().to_string();
                        let r = forge_git::run("git", &["checkout", &branch]);
                        if r.exit_ok {
                            let r2 = forge_git::run("git", &["rebase", &trunk]);
                            if !r2.exit_ok {
                                let _ = forge_git::run("git", &["rebase", "--abort"]);
                            }
                            let _ = forge_git::run("git", &["checkout", &trunk]);
                        }
                    }
                    _ => println!("  no auto-remediation for: {}", reason),
                }
            }
            db.record_remediation(&id);
            CommandOutcome::changed()
        }

        Commands::IdleWork => {
            let ready = db.ready_features();
            if !ready.is_empty() {
                println!("Features ready to develop:");
                for id in &ready {
                    let f = &db.features[id];
                    println!("  {} [{}] {}", id, f.status, f.problem);
                }
                return CommandOutcome::ok();
            }

            let open: Vec<(&String, &Feature)> = db
                .features
                .iter()
                .filter(|(_, f)| !f.status.is_done())
                .collect();
            if open.is_empty() {
                println!("No open features.");
                return CommandOutcome::ok();
            }

            let mut blockers: Vec<(&String, Vec<&String>)> = Vec::new();
            for (id, f) in &open {
                let missing: Vec<&String> = f
                    .dependencies
                    .iter()
                    .filter(|dep| db.features.get(*dep).is_none_or(|d| !d.status.is_done()))
                    .collect();
                if !missing.is_empty() {
                    blockers.push((id, missing));
                }
            }

            if blockers.is_empty() {
                println!("Nothing ready but no obvious blockers. Check phase dependencies:");
                for (id, _) in &open {
                    if let Some(pos) = db.group_position(id) {
                        println!("  {}: {}", id, pos);
                    }
                }
            } else {
                println!("Features blocked by open dependencies:");
                for (id, deps) in &blockers {
                    let dep_names: Vec<&str> = deps.iter().map(|d| d.as_str()).collect();
                    println!("  {} waiting on: {}", id, dep_names.join(", "));
                }
            }
            CommandOutcome::ok()
        }

        // --- Tier 5: Audit ---
        Commands::AuditFeatures => {
            let issues = db.audit_features_pure();
            if issues.is_empty() {
                println!("All features OK.");
            } else {
                for i in &issues {
                    println!("  {}", i);
                }
            }
            CommandOutcome::ok()
        }

        Commands::AuditGroups => {
            let issues = db.audit_groups();
            if issues.is_empty() {
                println!("All groups OK.");
            } else {
                for i in &issues {
                    println!("  {}", i);
                }
            }
            CommandOutcome::ok()
        }

        Commands::AuditGates => {
            let issues = db.audit_gates();
            if issues.is_empty() {
                println!("All gates fresh.");
            } else {
                for i in &issues {
                    println!("  {}", i);
                }
            }
            CommandOutcome::ok()
        }

        Commands::SetCiCommand { command } => {
            let path =
                match edit_project_config(db, "set-ci-command", |p| p.ci.command = command.clone())
                {
                    Ok(path) => path,
                    // Reported and handed back, never exited on: this arm is
                    // reached from the `forgectl shell` prompt as well as from the
                    // command line, and see [`edit_project_config`] for what
                    // exiting from here used to do to a session.
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        return CommandOutcome::failed();
                    }
                };
            println!("CI command updated in {}.", path.display());
            // The plan store's copy is now the stale one. Clearing it is the
            // migration, and it is the only reason this arm reports a dirty
            // database at all — the setting itself no longer lives there.
            let migrated = !db.ci_command.is_empty();
            db.ci_command.clear();
            CommandOutcome::from_dirty(migrated)
        }
        Commands::ShowCiCommand => {
            let command = db.effective_ci_command().to_string();
            if command.is_empty() {
                println!("No CI command configured.");
            } else {
                println!("{}", command);
            }
            // Provenance on stderr, never stdout: the plugin's Stop hook, the
            // skill and the backup command all parse this command's stdout,
            // and it has to stay the bare value it has always been.
            eprintln!(
                "{}",
                provenance(
                    &CI_COMMAND_KEY,
                    &command,
                    db.ci_command_source(),
                    db.config()
                )
            );
            CommandOutcome::ok()
        }
        Commands::SetDefaultBranch { branch } => {
            let path =
                match edit_project_config(db, "set-default-branch", |p| p.trunk = branch.clone()) {
                    Ok(path) => path,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        return CommandOutcome::failed();
                    }
                };
            println!("Default branch set to {} in {}.", branch, path.display());
            let migrated = !db.default_branch.is_empty();
            db.default_branch.clear();
            CommandOutcome::from_dirty(migrated)
        }
        Commands::ShowDefaultBranch => {
            let trunk = db.effective_default_branch().to_string();
            println!("{}", trunk);
            eprintln!(
                "{}",
                provenance(&TRUNK_KEY, &trunk, db.trunk_source(), db.config())
            );
            CommandOutcome::ok()
        }
        Commands::ShowCapabilities => show_capabilities(agent),
        // `run()` exits on this arm directly for an ordinary invocation —
        // the same optimization `CiExec` gets, and for the same reason
        // (`run_git_serve` reads no plan config to answer). `forgectl shell`
        // reaches here instead, the same way it reaches `CiExec`'s arm just
        // above: a session must survive this the way it survives any other
        // command's exit code, per `CommandOutcome`'s own doc comment on why
        // nothing in this dispatcher calls `std::process::exit`.
        Commands::GitServe { node, repo } => CommandOutcome::with_code(run_git_serve(&node, &repo)),
        // Unreachable in practice — `run()` intercepts this variant and exits
        // before `execute_command` is ever called, the same as `GitServe`
        // just above. Handled the same way for the same reason: `Commands`
        // must match exhaustively, and calling the real handler here rather
        // than `unreachable!()` means a refactor that ever did reach this arm
        // would still behave correctly instead of panicking.
        Commands::PlanMergeDriver {
            ancestor,
            current,
            other,
            marker_size,
            path,
        } => CommandOutcome::with_code(run_plan_merge_driver(
            &ancestor,
            &current,
            &other,
            &marker_size,
            &path,
        )),
    }
}

/// Decide and run the forced command: `forge_core::access::decide` answers
/// what to do, and a `Run` decision is executed with `forge_git`'s
/// stdio-inherited spawn — the only function in this codebase built for
/// relaying a live git wire-protocol pipe rather than capturing output. See
/// `forge_core::access`'s module docs for why the decision and the exec are
/// split across two crates.
/// The `forgectl plan-merge-driver` handler: pure argument-shuffling into
/// `forge_core::plan::merge_driver`, which does the actual merge and prints
/// its own diagnostic. Kept this thin on purpose — the argument contract
/// (`%O %A %B %L %P`, in that order) is git's, not ours, and the one thing
/// this layer owns is turning it into `merge_driver::DriverArgs`.
fn run_plan_merge_driver(
    ancestor: &Path,
    current: &Path,
    other: &Path,
    marker_size: &str,
    path: &str,
) -> i32 {
    let args = forge_core::plan::merge_driver::DriverArgs::parse(
        &ancestor.to_string_lossy(),
        &current.to_string_lossy(),
        &other.to_string_lossy(),
        marker_size,
        path,
    );
    forge_core::plan::merge_driver::run_driver(&args)
}

fn run_git_serve(node: &str, repo: &Path) -> i32 {
    let original = std::env::var("SSH_ORIGINAL_COMMAND").ok();
    match forge_core::access::decide(node, repo, original.as_deref()) {
        forge_core::access::ServeDecision::Refuse(why) => {
            eprintln!("forgectl: {why}");
            1
        }
        forge_core::access::ServeDecision::Run { verb, repo, env } => {
            match forge_git::run_inherited_env(
                "git",
                &[verb, repo.to_str().unwrap_or_default()],
                None,
                &env,
            ) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("forgectl: {e}");
                    1
                }
            }
        }
    }
}

/// Uncommitted paths in the trunk working tree, or `None` when there is
/// nothing to complain about.
///
/// Deliberately narrow. It fires only in the main checkout with HEAD on the
/// configured trunk, because that is the actual hazard: work stranded where no
/// branch will ever carry it. A dirty *feature* worktree is just work in
/// progress, and a guard that fired there would be noise.
fn trunk_dirt(db: &Database) -> Option<Vec<String>> {
    if forge_git::git_is_worktree_clean() {
        return None;
    }
    if forge_git::git_is_linked_worktree() {
        return None;
    }
    let trunk = db.effective_default_branch();
    match forge_git::git_current_branch() {
        Some(b) if b == trunk => Some(forge_git::git_dirty_paths()),
        _ => None,
    }
}

/// Why `tree-status` has no opinion about this working tree.
///
/// These are stable tokens, not prose: callers match on them, so they must not
/// drift with wording. `trunk_dirt` collapses all of these into `None`, which
/// is why a machine caller could not previously tell "clean" from "this
/// question does not apply here".
#[derive(Debug, Clone, PartialEq, Eq)]
enum NotApplicable {
    NotARepo,
    NoDatabase,
    LinkedWorktree,
    OffTrunk,
}

impl NotApplicable {
    fn token(&self) -> &'static str {
        match self {
            NotApplicable::NotARepo => "not-a-repo",
            NotApplicable::NoDatabase => "no-database",
            NotApplicable::LinkedWorktree => "linked-worktree",
            NotApplicable::OffTrunk => "off-trunk",
        }
    }

    fn explain(&self) -> &'static str {
        match self {
            NotApplicable::NotARepo => "not inside a git repository",
            NotApplicable::NoDatabase => "no forgectl database — this repo is not forge-managed",
            NotApplicable::LinkedWorktree => {
                "inside a linked worktree — trunk lives in the main checkout"
            }
            NotApplicable::OffTrunk => "HEAD is not on the trunk branch",
        }
    }
}

/// The whole answer `tree-status` gives, independent of how it is rendered.
#[derive(Debug, Clone)]
struct TreeReport {
    trunk: String,
    branch: Option<String>,
    /// Dirty paths, each with the features whose touchpoints claim it.
    dirty: Vec<(String, Vec<String>)>,
    not_applicable: Option<NotApplicable>,
}

impl TreeReport {
    /// 0 clean, 1 dirty, 128 not applicable — git's convention, where 128 is
    /// "I could not answer" rather than a boolean.
    fn exit_code(&self) -> i32 {
        match (&self.not_applicable, self.dirty.is_empty()) {
            (Some(_), _) => 128,
            (None, true) => 0,
            (None, false) => 1,
        }
    }

    fn state(&self) -> &'static str {
        match (&self.not_applicable, self.dirty.is_empty()) {
            (Some(_), _) => "not-applicable",
            (None, true) => "clean",
            (None, false) => "dirty",
        }
    }
}

/// Assemble the report. Split from rendering so every output form and every
/// test sees the same answer.
fn tree_report(db: &Database) -> TreeReport {
    let trunk = db.effective_default_branch().to_string();
    let branch = forge_git::git_current_branch();
    let mut report = TreeReport {
        trunk: trunk.clone(),
        branch: branch.clone(),
        dirty: Vec::new(),
        not_applicable: None,
    };
    if !forge_git::run("git", &["rev-parse", "--is-inside-work-tree"]).exit_ok {
        report.not_applicable = Some(NotApplicable::NotARepo);
        return report;
    }
    if forge_git::git_is_linked_worktree() {
        report.not_applicable = Some(NotApplicable::LinkedWorktree);
        return report;
    }
    match &branch {
        Some(b) if *b == trunk => {}
        _ => {
            report.not_applicable = Some(NotApplicable::OffTrunk);
            return report;
        }
    }
    report.dirty = forge_git::git_dirty_paths()
        .into_iter()
        .map(|path| {
            let claims = features_claiming(db, &path);
            (path, claims)
        })
        .collect();
    report
}

/// Render a report in whichever form was asked for, and hand back the answer.
///
/// This used to be `-> !` and end in `std::process::exit`, which is the one
/// thing a command arm must not do: inside `forgectl shell` it took the session
/// down with it, so a `tree-status` typed mid-session ended the shell, skipped
/// every line after it, and reported its own verdict as the session's — over
/// the top of an earlier save that had failed and was the only thing the
/// shell's exit code is supposed to answer for.
fn print_tree_report(report: &TreeReport, porcelain: bool, json: bool) -> CommandOutcome {
    if json {
        let out = serde_json::json!({
            "applicable": report.not_applicable.is_none(),
            "reason": report.not_applicable.as_ref().map(|r| r.token()),
            "branch": report.branch,
            "trunk": report.trunk,
            "state": report.state(),
            "paths": report.dirty.iter().map(|(p, t)| serde_json::json!({
                "path": p,
                "touchpoints": t,
            })).collect::<Vec<_>>(),
        });
        match serde_json::to_string(&out) {
            Ok(j) => println!("{}", j),
            Err(e) => eprintln!("Error: {}", e),
        }
    } else if porcelain {
        println!(
            "applicable {}",
            if report.not_applicable.is_none() {
                1
            } else {
                0
            }
        );
        if let Some(reason) = &report.not_applicable {
            println!("reason {}", reason.token());
        }
        if let Some(branch) = &report.branch {
            println!("branch {}", branch);
        }
        println!("trunk {}", report.trunk);
        println!("state {}", report.state());
        for (path, claims) in &report.dirty {
            if claims.is_empty() {
                println!("path {}", path);
            } else {
                println!("path {} {}", path, claims.join(" "));
            }
        }
    } else if let Some(reason) = &report.not_applicable {
        println!("not applicable: {}", reason.explain());
    } else if report.dirty.is_empty() {
        println!("trunk {}, on trunk, clean", report.trunk);
    } else {
        println!(
            "trunk {}, on trunk, {} uncommitted path(s)",
            report.trunk,
            report.dirty.len()
        );
        for (path, claims) in &report.dirty {
            match claims.as_slice() {
                [] => println!("  {}", path),
                ids => println!("  {}  (touchpoint of: {})", path, ids.join(", ")),
            }
        }
        println!("Capture them with: forgectl capture <id> [-- <paths>]");
    }
    CommandOutcome::with_code(report.exit_code())
}

/// Features whose declared touchpoints cover `path`.
///
/// The body lives in `forge_core::dag` so that `select_batch`, which has to
/// ask the same path-vs-touchpoint question about two features rather than
/// about a dirty file, gets the answer from the same rule this command
/// renders — see `forge_core::touchpoint_covers`.
fn features_claiming(db: &Database, path: &str) -> Vec<String> {
    forge_core::features_claiming(&db.features, path)
}

/// Whether `auto-loop` should stop after a tick that came back with `tick`.
///
/// A refusal means the tick did nothing, and the reason it gave — a dirty
/// trunk, almost always — is one the next tick meets unchanged. For a bounded
/// run that is the end of the story: it was asked for `max` ticks and there is
/// nothing left for them to do, so it stops and reports the refusal.
///
/// `--max 0` is a different question. That is the daemon shape, and it is
/// verbatim what `forge-supervisor` spawns by default: it was asked to keep
/// going until something stops it, and a trunk somebody cleans a minute from
/// now is precisely what the next tick should pick up. Breaking there turned a
/// loop that used to wait out a dirty trunk into one that exits 6 immediately
/// and takes its supervisor's whole restart budget down with it.
///
/// A tick that *failed* never stops the loop: one feature's gate erroring says
/// nothing about the next tick, and the folded outcome still carries it.
fn auto_loop_stops_here(max: u32, tick: CommandOutcome) -> bool {
    max > 0 && tick.exit_code() == EXIT_REFUSED
}

/// Refuse to hand out new work on a dirty trunk, unless told not to care.
/// Returns true when the caller should stop.
fn refuse_on_dirty_trunk(db: &Database, allow_dirty: bool, what: &str) -> bool {
    if allow_dirty {
        return false;
    }
    let dirt = match trunk_dirt(db) {
        Some(d) if !d.is_empty() => d,
        _ => return false,
    };
    let trunk = db.effective_default_branch();
    // stderr, like every other refusal that carries a non-zero status. The
    // caller that reads this is `workctl`, which builds its report of a failed
    // forge subprocess out of stderr — with the refusal on stdout it had
    // nothing there but the version banner, and duly reported
    // "forge ensure-worktree failed: forgectl 0.1.0 (…) · by superfield.co".
    eprintln!(
        "Refusing to {}: {} has {} uncommitted path(s).",
        what,
        trunk,
        dirt.len()
    );
    eprintln!(
        "  Starting work on a dirty base strands those edits where no branch will carry them."
    );
    eprintln!("  Capture them first:  forgectl capture <id>");
    eprintln!("  Or override:         forgectl {} --allow-dirty", what);
    true
}

/// A span of seconds as the coarsest unit that still says something useful.
///
/// Claim ages are read to answer one question — is this worth waiting for, or
/// is it dead — and a raw epoch (which is what the feature view used to print)
/// answers it only for a reader willing to do arithmetic.
fn human_duration(secs: u64) -> String {
    match secs {
        0..=89 => format!("{}s", secs),
        90..=5399 => format!("{}m", secs / 60),
        5400..=172_799 => format!("{:.1}h", secs as f64 / 3600.0),
        _ => format!("{:.1}d", secs as f64 / 86_400.0),
    }
}

/// One line describing what a claim currently means, or `None` when there is
/// nothing to say about it.
///
/// Shared by every surface that reports a claim so they cannot drift into
/// disagreeing about the same feature — the drift that let `show-plan` call a
/// two-day-dead claim "claimed by worker-race" while `select-next` was
/// already handing that very feature to whoever asked next.
fn claim_line(state: &ClaimState) -> Option<String> {
    match state {
        ClaimState::Unclaimed => None,
        ClaimState::Held { by, secs_held } => Some(format!(
            "claimed by {} ({} ago)",
            by,
            human_duration(*secs_held)
        )),
        ClaimState::Expired { by, secs_ago } => Some(format!(
            "claim expired ({}, lease ran out {} ago) \u{2014} free to take",
            by,
            human_duration(*secs_ago)
        )),
        ClaimState::Released { by } => Some(format!("claim released ({}, done)", by)),
    }
}

/// The claim state as a stable machine-readable token for JSON consumers.
/// Separate from [`claim_line`] on purpose: the prose there is free to be
/// reworded, these tokens are not.
fn claim_state_label(state: &ClaimState) -> &'static str {
    match state {
        ClaimState::Unclaimed => "unclaimed",
        ClaimState::Held { .. } => "held",
        ClaimState::Expired { .. } => "expired",
        ClaimState::Released { .. } => "released",
    }
}

/// `YYYY-MM` for a completion timestamp.
///
/// The mapping itself lives beside the one the archive's directory names use,
/// so that what `archive-status --month` accepts and what the load recognises
/// as a month cannot drift apart; see [`forge_core::plan::schema::month_label`].
fn month_label(at: u64) -> String {
    schema::month_label(schema::utc_year_month(at))
}

/// What `forgectl ci grep` prints, a line at a time.
///
/// Pure, and separate from the arm that prints it, so the format criterion 5
/// names — run id, date, matching line — is covered by a test rather than by
/// reading the code. Unreadable partitions are listed after the hits and never
/// instead of them: one bad `.gz` must not turn "here are three matches" into
/// silence, which is the whole point of `grep` handing back both lists.
fn grep_lines(root: &Path, pattern: &str, report: &forge_ci::log::GrepReport) -> Vec<String> {
    let mut out = Vec::new();
    // Date, run and line on one line each, so the output of a search is itself
    // something to grep.
    for hit in &report.matches {
        out.push(format!(
            "{}  {}  {}  {}",
            forge_ci::log::day_label(hit.day),
            hit.run_id,
            hit.kind,
            hit.line
        ));
    }
    if report.matches.is_empty() {
        out.push(format!(
            "No CI log under {} holds '{}'.",
            root.display(),
            pattern
        ));
    } else {
        out.push(format!(
            "{} line(s) in {}",
            report.matches.len(),
            root.display()
        ));
    }
    for why in &report.unreadable {
        out.push(format!("unsearched: {}", why));
    }
    out
}

/// The same content as JSON, for consumption rather than reading.
fn grep_json(root: &Path, pattern: &str, report: &forge_ci::log::GrepReport) -> serde_json::Value {
    let matches: Vec<serde_json::Value> = report
        .matches
        .iter()
        .map(|hit| {
            serde_json::json!({
                "date": forge_ci::log::day_label(hit.day),
                "run_id": hit.run_id,
                "kind": hit.kind,
                "line": hit.line,
                "file": hit.file.display().to_string(),
            })
        })
        .collect();
    serde_json::json!({
        "root": root.display().to_string(),
        "pattern": pattern,
        "matches": matches,
        "unsearched": report.unreadable,
    })
}

/// Answer every `forgectl node` subcommand.
///
/// Takes the resolved configuration rather than the `Database` because none of
/// `init`/`show`'s state is in the plan: `node_key_path`, `node_label` and
/// `agent_name` are global-config keys (§4), and the key itself is a file
/// beside them. `claim`/`release-agent-claims`/`who-holds` do touch the plan
/// store — `config.store_path`, resolved the same way every other command's
/// `--db` is — but only its ephemeral `refs/forge/...` namespace (§2), never
/// its committed files, so every arm here stays outside the commit path.
///
/// So no arm returns a dirty outcome. `init` writes a key file and the claim
/// commands write bare refs; a dirty outcome is what makes `run` call
/// `db.save`, which would commit the plan (and bootstrap a store where there
/// was none) on commands whose whole effect lies elsewhere.
///
/// `init`/`show` contact no peer — `node pair`/`node join` are §7's other
/// half. `claim`/`who-holds` do, but only the peers named on the command
/// line: see `forge_core::claim_ack`'s module docs for why.
fn run_node_command(
    config: &forge_core::config::Config,
    command: NodeCommands,
    now: u64,
) -> CommandOutcome {
    use forge_core::node;
    let key_path = config.node_key_path.value.clone();
    match command {
        NodeCommands::Init => match node::create(&key_path, &init_comment(config)) {
            Ok((identity, node::Created::Generated)) => {
                println!(
                    "Generated this node's key at {}",
                    identity.key_path.display()
                );
                print_node_identity(config, &identity);
                CommandOutcome::ok()
            }
            Ok((identity, node::Created::AlreadyThere)) => {
                // Exit 0 and not a refusal: a second `node init` asked for a
                // key to exist and one does. An agent that runs it at the top
                // of every session must not read that as a failure.
                println!(
                    "This node already has a key at {} \u{2014} keeping it.",
                    identity.key_path.display()
                );
                print_node_identity(config, &identity);
                CommandOutcome::ok()
            }
            Err(why) => {
                eprintln!("Error: {}", why);
                CommandOutcome::failed()
            }
        },

        NodeCommands::Show => {
            match node::load(&key_path) {
                Ok(Some(identity)) => {
                    print_node_identity(config, &identity);
                    CommandOutcome::ok()
                }
                // Not a refusal either, and this is criterion 4's shape: having no
                // node key is the ordinary state of single-player, so the command
                // that reports it answers rather than complains.
                Ok(None) => {
                    println!("This node has no key at {}.", key_path.display());
                    println!(
                        "Nothing needs one: claims, selection and merges work without it, and an \
                     unnamed caller gets a per-process agent name rather than a shared one."
                    );
                    println!("Run `forgectl node init` to make one, before there is a peer to name it to.");
                    print_caller_line(config);
                    CommandOutcome::ok()
                }
                Err(why) => {
                    eprintln!("Error: {}", why);
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::Pair {
            listen,
            port,
            ttl_mins,
            allow_unattended,
            max_skew_secs,
            authorized_keys,
        } => {
            let Some(identity) = node_identity_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to pair into.");
                return CommandOutcome::refused();
            };
            let bind_ip: std::net::IpAddr = match &listen {
                None => std::net::IpAddr::from([127, 0, 0, 1]),
                Some(addr) => match addr.parse() {
                    Ok(ip) => ip,
                    Err(e) => {
                        println!("--listen {addr:?} is not an IP address: {e}");
                        return CommandOutcome::refused();
                    }
                },
            };
            let env_name = config.cluster_secret_env.value.trim().to_string();
            let unattended_secret: Option<(String, Vec<u8>)> = if allow_unattended {
                if env_name.is_empty() {
                    println!(
                        "--allow-unattended needs `cluster.secret_env` set in the global \
                         config; it names nothing."
                    );
                    return CommandOutcome::refused();
                }
                match std::env::var(&env_name) {
                    Ok(v) if !v.is_empty() => Some((env_name.clone(), v.into_bytes())),
                    _ => {
                        println!(
                            "--allow-unattended needs ${env_name} set in this process's \
                             environment; it is unset."
                        );
                        return CommandOutcome::refused();
                    }
                }
            } else {
                None
            };
            let ak_path = match resolve_authorized_keys_path(authorized_keys) {
                Ok(p) => p,
                Err(e) => {
                    println!("{e}");
                    return CommandOutcome::refused();
                }
            };
            let ttl = std::time::Duration::from_secs(ttl_mins.saturating_mul(60));
            let session =
                match forge_core::pairing::PairSession::bind(&identity.id, bind_ip, port, ttl) {
                    Ok(s) => s,
                    Err(e) => {
                        println!("{e}");
                        return CommandOutcome::refused();
                    }
                };
            let addr = match session.local_addr() {
                Ok(a) => a,
                Err(e) => {
                    println!("{e}");
                    return CommandOutcome::refused();
                }
            };
            println!(
                "Pairing open for {ttl_mins}m on {addr} — on the joining node run:\n  \
                 forgectl node join {addr} --code {}",
                session.code_string()
            );
            if unattended_secret.is_some() {
                println!("  (also accepting unattended joins via ${env_name})");
            }
            let repo_bare = forge_core::plan::paths::bare_dir(&store);
            let signer = node::Signer::for_config(config);
            let self_id = identity.id.clone();
            let door = unattended_secret.as_ref().map(|(name, secret)| {
                forge_core::pairing::UnattendedDoor {
                    env_name: name.as_str(),
                    secret: secret.as_slice(),
                    max_skew_secs,
                }
            });
            let run_outcome = session.run(&identity, door, |admission| {
                let entry = forge_core::roster::RosterEntry {
                    id: admission.node_id.clone(),
                    label: admission.label.clone(),
                    url: admission.url.clone(),
                    pubkey: admission.pubkey_line.clone(),
                };
                forge_core::roster::write_entry(
                    &store,
                    &entry,
                    &signer,
                    &format!("admit {}", admission.node_id),
                )?;
                forge_core::access::reconcile(&store, &ak_path, &repo_bare, &self_id).map(|_| ())
            });
            match run_outcome {
                Ok(summary) => {
                    let close = match summary.close {
                        forge_core::pairing::PairClose::SingleClaim => "code claimed",
                        forge_core::pairing::PairClose::TimedOut => "timed out",
                    };
                    println!(
                        "Pairing session closed ({close}); admitted {} peer(s).",
                        summary.admitted.len()
                    );
                    CommandOutcome::ok()
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::Join {
            addr,
            code,
            unattended,
            label,
            authorized_keys,
        } => {
            let Some(identity) = node_identity_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to join into.");
                return CommandOutcome::refused();
            };
            let ak_path = match resolve_authorized_keys_path(authorized_keys) {
                Ok(p) => p,
                Err(e) => {
                    println!("{e}");
                    return CommandOutcome::refused();
                }
            };
            let joined = if unattended {
                let env_name = config.cluster_secret_env.value.trim();
                if env_name.is_empty() {
                    println!(
                        "--unattended needs `cluster.secret_env` set in the global config; it \
                         names nothing."
                    );
                    return CommandOutcome::refused();
                }
                let secret = match std::env::var(env_name) {
                    Ok(v) if !v.is_empty() => v,
                    _ => {
                        println!(
                            "--unattended needs ${env_name} set in this process's environment; \
                             it is unset."
                        );
                        return CommandOutcome::refused();
                    }
                };
                forge_core::pairing::join_via_unattended(
                    &identity,
                    &label,
                    "",
                    &addr,
                    secret.as_bytes(),
                )
            } else {
                let Some(code_text) = code.as_deref() else {
                    println!("`node join` needs --code (or --unattended).");
                    return CommandOutcome::refused();
                };
                let parsed = match forge_core::pairing::PairingCode::parse(code_text) {
                    Ok(c) => c,
                    Err(e) => {
                        println!("{e}");
                        return CommandOutcome::refused();
                    }
                };
                forge_core::pairing::join_via_code(&identity, &label, "", &addr, &parsed)
            };
            match joined {
                Ok(outcome) => {
                    println!("Paired with {}.", outcome.node_id);
                    let entry = forge_core::roster::RosterEntry {
                        id: outcome.node_id.clone(),
                        label: String::new(),
                        url: addr.clone(),
                        pubkey: outcome.pubkey.clone(),
                    };
                    let signer = node::Signer::for_config(config);
                    if let Err(e) = forge_core::roster::write_entry(
                        &store,
                        &entry,
                        &signer,
                        &format!("learn {}", outcome.node_id),
                    ) {
                        eprintln!("Error recording {}: {e}", outcome.node_id);
                        return CommandOutcome::failed();
                    }
                    let repo_bare = forge_core::plan::paths::bare_dir(&store);
                    if let Err(e) =
                        forge_core::access::reconcile(&store, &ak_path, &repo_bare, &identity.id)
                    {
                        eprintln!("Error reconciling {}: {e}", ak_path.display());
                        return CommandOutcome::failed();
                    }
                    println!("Roster updated; syncing.");
                    CommandOutcome::ok()
                }
                Err(e) => {
                    println!("Join refused: {e}");
                    CommandOutcome::refused()
                }
            }
        }

        NodeCommands::List => {
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to list.");
                return CommandOutcome::refused();
            };
            let entries = forge_core::roster::list(&store);
            if entries.is_empty() {
                println!("The roster is empty.");
            } else {
                println!("Roster ({} peer(s)):", entries.len());
                for e in &entries {
                    let label = if e.label.is_empty() {
                        "(no label)"
                    } else {
                        e.label.as_str()
                    };
                    println!("  {}  {label}  {}", e.id, e.url);
                }
            }
            if config.peers.value.is_empty() {
                println!("No bootstrap seeds configured (`peers:` in .forgectl.yaml).");
            } else {
                println!("Bootstrap seeds:");
                for seed in &config.peers.value {
                    match forge_core::roster::classify_seed(&store, seed) {
                        Ok((id, location)) => println!("  known: {id} = {location}"),
                        Err(why) => println!("  {why}"),
                    }
                }
            }
            CommandOutcome::ok()
        }

        NodeCommands::Remove {
            id,
            authorized_keys,
        } => {
            let Some(self_id) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to remove.");
                return CommandOutcome::refused();
            };
            let signer = node::Signer::for_config(config);
            match forge_core::roster::remove_entry(&store, &id, &signer, &format!("revoke {id}")) {
                Ok(true) => {
                    println!(
                        "Revoked {id} in the roster. This node's authorized_keys will drop it \
                         now; every other node keeps ssh access for {id} until it runs \
                         `forgectl node reconcile-keys` itself — there is no sync daemon yet to \
                         do that for it."
                    );
                    match resolve_authorized_keys_path(authorized_keys) {
                        Ok(ak_path) => {
                            let repo_bare = forge_core::plan::paths::bare_dir(&store);
                            match forge_core::access::reconcile(&store, &ak_path, &repo_bare, &self_id)
                            {
                                Ok(r) => println!(
                                    "This node's authorized_keys reconciled: {} admitted, {} revoked.",
                                    r.admitted, r.revoked
                                ),
                                Err(e) => eprintln!(
                                    "Warning: revoked in the roster, but could not reconcile \
                                     authorized_keys: {e}"
                                ),
                            }
                        }
                        Err(e) => eprintln!(
                            "Warning: revoked in the roster, but could not reconcile \
                             authorized_keys: {e}"
                        ),
                    }
                    CommandOutcome::ok()
                }
                Ok(false) => {
                    println!("{id} is not in the roster; nothing to revoke.");
                    CommandOutcome::ok()
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::ReconcileKeys { authorized_keys } => {
            let Some(self_id) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to reconcile.");
                return CommandOutcome::refused();
            };
            let ak_path = match resolve_authorized_keys_path(authorized_keys) {
                Ok(p) => p,
                Err(e) => {
                    println!("{e}");
                    return CommandOutcome::refused();
                }
            };
            let repo_bare = forge_core::plan::paths::bare_dir(&store);
            match forge_core::access::reconcile(&store, &ak_path, &repo_bare, &self_id) {
                Ok(r) => {
                    println!(
                        "Reconciled {}: {} admitted, {} revoked.",
                        ak_path.display(),
                        r.admitted,
                        r.revoked
                    );
                    CommandOutcome::ok()
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::Claim {
            task,
            peers,
            ack_timeout_secs,
            lease_secs,
        } => {
            let Some(self_node) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let caller = forge_core::node::caller_identity(config);
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to claim in.");
                return CommandOutcome::refused();
            };
            let peers = match parse_peers(&peers) {
                Ok(p) => p,
                Err(why) => {
                    println!("{why}");
                    return CommandOutcome::refused();
                }
            };
            match forge_core::claim_ack::attempt_claim(&forge_core::claim_ack::ClaimRequest {
                self_store: &store,
                self_node: &self_node,
                agent: &caller.id,
                task: &task,
                peers: &peers,
                now,
                ack_timeout_secs,
                lease_secs,
            }) {
                Ok(forge_core::claim_ack::ClaimOutcome::Held {
                    agent,
                    since,
                    acked_by,
                    unreachable,
                }) => {
                    println!("Held {task} for {agent} (since {since})");
                    if !acked_by.is_empty() {
                        println!("  acked by: {}", acked_by.join(", "));
                    }
                    if !unreachable.is_empty() {
                        println!(
                            "  unreachable, skipped (suspect): {}",
                            unreachable.join(", ")
                        );
                    }
                    CommandOutcome::ok()
                }
                Ok(forge_core::claim_ack::ClaimOutcome::Nacked { winner }) => {
                    println!("Nacked {task}: {winner} holds it. Not started.");
                    CommandOutcome::refused()
                }
                Err(why) => {
                    eprintln!("Error: {}", why);
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::ReleaseAgentClaims { agent } => {
            let Some(self_node) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to release.");
                return CommandOutcome::refused();
            };
            let released =
                forge_core::claim_ack::release_claims_of_dead_agent(&store, &self_node, &agent);
            if released.is_empty() {
                println!("{agent} held no claims in this node's namespace.");
            } else {
                println!("Released {}: {}", agent, released.join(", "));
            }
            CommandOutcome::ok()
        }

        NodeCommands::WhoHolds {
            task,
            peers,
            lease_secs,
        } => {
            let Some(self_node) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to fold.");
                return CommandOutcome::refused();
            };
            let peers = match parse_peers(&peers) {
                Ok(p) => p,
                Err(why) => {
                    println!("{why}");
                    return CommandOutcome::refused();
                }
            };
            let known: std::collections::HashMap<&str, &std::path::Path> = peers
                .iter()
                .map(|p| (p.node_id.as_str(), p.store.as_path()))
                .collect();
            let reachable = |node: &str| -> bool {
                if node == self_node {
                    return true;
                }
                known
                    .get(node)
                    .is_some_and(|s| forge_core::plan::git::repo_reachable(s))
            };
            let candidates = forge_core::claim_ack::candidates_for(&store, &task);
            match forge_core::claim_ack::winner(&task, &candidates, now, lease_secs, &reachable) {
                Some(c) => println!(
                    "{task}: held by {} (agent {}, since {})",
                    c.node, c.record.agent, c.record.since
                ),
                None => println!("{task}: unclaimed (or every claimant has expired)"),
            }
            CommandOutcome::ok()
        }

        NodeCommands::SyncPlan { peer } => {
            let Some(self_node) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to sync into.");
                return CommandOutcome::refused();
            };
            let peer = match parse_peers(std::slice::from_ref(&peer)) {
                Ok(p) => p.into_iter().next().expect("parse_peers of one entry"),
                Err(why) => {
                    println!("{why}");
                    return CommandOutcome::refused();
                }
            };
            if !forge_core::plan::git::repo_reachable(&peer.store) {
                println!(
                    "{} is unreachable at {}; nothing to sync.",
                    peer.node_id,
                    peer.store.display()
                );
                return CommandOutcome::refused();
            }
            let mine = config.forge_protocol_version.value;
            match forge_core::protocol::read_announced(&peer.store, &peer.node_id) {
                None => {
                    println!(
                        "{} has not announced a protocol version (run `forgectl peer-status` \
                         there first); refusing to sync rather than guess whether it is \
                         compatible.",
                        peer.node_id
                    );
                    CommandOutcome::refused()
                }
                Some(theirs) if !forge_core::protocol::compatible(theirs) => {
                    println!(
                        "{}",
                        forge_core::protocol::incompatibility_message(&peer.node_id, mine, theirs)
                    );
                    CommandOutcome::refused()
                }
                Some(theirs) => {
                    let url = match forge_core::plan::git::arg(&peer.store) {
                        Ok(p) => format!("file://{p}"),
                        Err(why) => {
                            eprintln!("Error: {why}");
                            return CommandOutcome::failed();
                        }
                    };
                    match forge_core::plan::sync_plan_from(
                        &store,
                        &url,
                        forge_core::plan::PLAN_BRANCH,
                    ) {
                        Ok(()) => {
                            println!(
                                "{self_node}: synced plan branch from {} (protocol {theirs}, \
                                 compatible with this node's {mine}).",
                                peer.node_id
                            );
                            CommandOutcome::ok()
                        }
                        Err(why) => {
                            eprintln!("Error: {why}");
                            CommandOutcome::failed()
                        }
                    }
                }
            }
        }
    }
}

/// This node's own protocol-version report: announce this node's resolved
/// `forge_protocol_version` into its own plan store, and print it alongside
/// the compatible range this build accepts from a peer. See
/// `Commands::PeerStatus`'s doc comment and `forge_core::protocol`'s module
/// docs for why this is a ref write rather than a network service.
///
/// Also announces this node's `node.labels` (`scheduled-mode-dag`'s
/// `runs-on:` match) in the same call — one report, two facts, the same ref
/// namespace `announce`/`announce_labels` both write into — rather than a
/// second command or a second channel for what is still "what this node
/// is/can do".
fn run_peer_status(config: &forge_core::config::Config) -> CommandOutcome {
    let key_path = config.node_key_path.value.clone();
    let Some(self_node) = node_id_or_refuse(&key_path) else {
        return CommandOutcome::refused();
    };
    let Some(store) = config.store_path.clone() else {
        println!("No plan store resolved for this invocation; nothing to announce into.");
        return CommandOutcome::refused();
    };
    let version = config.forge_protocol_version.value;
    if let Err(why) = forge_core::protocol::announce(&store, &self_node, version) {
        eprintln!("Error: {why}");
        return CommandOutcome::failed();
    }
    let labels = config.node_labels.value.clone();
    if let Err(why) = forge_core::protocol::announce_labels(&store, &self_node, &labels) {
        eprintln!("Error: {why}");
        return CommandOutcome::failed();
    }
    println!("Node id: {self_node}");
    println!(
        "Protocol version: {version} (this build accepts {}-{})",
        forge_core::protocol::MIN_COMPATIBLE_PROTOCOL_VERSION,
        forge_core::protocol::PROTOCOL_VERSION
    );
    if labels.is_empty() {
        println!("Labels: (none) \u{2014} set node.labels in the global config so a runs-on: step can be matched to this node");
    } else {
        println!("Labels: {}", labels.join(", "));
    }
    CommandOutcome::ok()
}

/// Parse repeated `--peer-repo <node-id>=<path>` flags into
/// [`forge_core::ci_queue::RepoPeer`]s — the code-repo twin of
/// [`parse_peers`], kept a separate function (rather than the same one) for
/// the reason `forge_core::ci_queue::RepoPeer`'s own doc comment gives: a
/// code-repo address and a plan-store address are not the same peer, even
/// when they name the same node.
fn parse_repo_peers(raw: &[String]) -> Result<Vec<forge_core::ci_queue::RepoPeer>, String> {
    raw.iter()
        .map(|spec| {
            let (node_id, path) = spec.split_once('=').ok_or_else(|| {
                format!("--peer-repo {spec:?} is not `<node-id>=<path>` (missing `=`)")
            })?;
            if node_id.is_empty() || path.is_empty() {
                return Err(format!(
                    "--peer-repo {spec:?} is not `<node-id>=<path>` (empty node id or path)"
                ));
            }
            Ok(forge_core::ci_queue::RepoPeer {
                node_id: node_id.to_string(),
                repo: std::path::PathBuf::from(path),
            })
        })
        .collect()
}

/// Everything `forgectl ci-enqueue` needs off the command line.
struct CiEnqueueArgs {
    sha: String,
    step: String,
    workflow: String,
    image: Option<String>,
    repo: Option<PathBuf>,
    peer_repos: Vec<String>,
    json: bool,
}

/// `forgectl ci-enqueue`: publish one step so any node's `ci-worker` can pull
/// it. See `Commands::CiEnqueue`'s doc comment for the ordering guarantee
/// this refuses to violate.
fn run_ci_enqueue(
    config: &forge_core::config::Config,
    args: &CiEnqueueArgs,
    now: u64,
) -> CommandOutcome {
    let key_path = config.node_key_path.value.clone();
    let Some(self_node) = node_id_or_refuse(&key_path) else {
        return CommandOutcome::refused();
    };
    let Some(store) = config.store_path.clone() else {
        println!("No plan store resolved for this invocation; nothing to queue into.");
        return CommandOutcome::refused();
    };
    let Some(image) = args.image.as_deref().filter(|i| !i.is_empty()) else {
        eprintln!(
            "ci-enqueue has no image to confine the step in \u{2014} pass --image (see \
             docs/technical/universal-isolation.md: there is no unconfined fallback)"
        );
        return CommandOutcome::refused();
    };
    let definition = match read_step_definition(&args.step) {
        Ok(text) => text,
        Err(why) => {
            eprintln!("{}", why);
            return CommandOutcome::refused();
        }
    };
    let step = match forge_ci::exec::parse_step_yaml(&definition) {
        Ok(step) => step,
        Err(why) => {
            eprintln!("{}", why);
            return CommandOutcome::refused();
        }
    };
    let code_peers = match parse_repo_peers(&args.peer_repos) {
        Ok(p) => p,
        Err(why) => {
            println!("{why}");
            return CommandOutcome::refused();
        }
    };
    let repo = args
        .repo
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    match forge_core::ci_queue::enqueue(&forge_core::ci_queue::EnqueueRequest {
        repo: &repo,
        plan_store: &store,
        self_node: &self_node,
        sha: &args.sha,
        workflow: &args.workflow,
        step: &step,
        image: Some(image),
        code_peers: &code_peers,
        now,
    }) {
        Ok(record) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "job_id": record.job_id,
                        "sha": record.sha,
                        "workflow": record.workflow,
                        "step": record.step.id,
                        "image": record.image,
                        "job_ref": record.job_ref,
                        "source_node": record.source_node,
                        "enqueued_at": record.enqueued_at,
                    })
                );
            } else {
                println!(
                    "Queued {} ({} {} on {}); reachable at {} peer repo(s).",
                    record.job_id,
                    record.workflow,
                    record.step.id,
                    &record.sha[..record.sha.len().min(12)],
                    code_peers.len(),
                );
            }
            CommandOutcome::ok()
        }
        Err(why) => {
            eprintln!("Error: {}", why);
            CommandOutcome::refused()
        }
    }
}

/// Everything `forgectl ci-worker` needs off the command line.
struct CiWorkerArgs {
    peers: Vec<String>,
    slots: usize,
    repo: Option<PathBuf>,
    ack_timeout_secs: u64,
    lease_secs: u64,
    log_root: Option<PathBuf>,
    work_root: Option<PathBuf>,
    slot_dir: Option<PathBuf>,
    json: bool,
}

/// `forgectl ci-worker`: one pull-scheduling pass. See `Commands::CiWorker`'s
/// doc comment and `forge_ci::worker`'s module docs for what this composes.
fn run_ci_worker(
    config: &forge_core::config::Config,
    args: &CiWorkerArgs,
    now: u64,
) -> CommandOutcome {
    let key_path = config.node_key_path.value.clone();
    let Some(self_node) = node_id_or_refuse(&key_path) else {
        return CommandOutcome::refused();
    };
    let Some(store) = config.store_path.clone() else {
        println!("No plan store resolved for this invocation; nothing to claim in.");
        return CommandOutcome::refused();
    };
    if args.slots == 0 {
        eprintln!("--slots 0 means this node runs nothing; pass at least 1.");
        return CommandOutcome::refused();
    }
    let peers = match parse_peers(&args.peers) {
        Ok(p) => p,
        Err(why) => {
            println!("{why}");
            return CommandOutcome::refused();
        }
    };
    let caller = forge_core::node::caller_identity(config);
    let labels = config.node_labels.value.clone();
    let repo = args
        .repo
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let node_root = forge_ci::log::node_root(config);
    let log_root = args
        .log_root
        .clone()
        .unwrap_or_else(|| forge_ci::log::log_root(config));
    let work_root = args
        .work_root
        .clone()
        .unwrap_or_else(|| node_root.join("ci-exec"));
    let slot_dir = args
        .slot_dir
        .clone()
        .unwrap_or_else(|| node_root.join("slots"));

    let request = forge_ci::worker::WorkerRequest {
        plan_store: &store,
        self_node: &self_node,
        agent: &caller.id,
        repo: &repo,
        peers: &peers,
        labels: &labels,
        slots: args.slots,
        slot_dir: &slot_dir,
        work_root: &work_root,
        log_root: &log_root,
        now,
        ack_timeout_secs: args.ack_timeout_secs,
        lease_secs: args.lease_secs,
    };

    match forge_ci::worker::run_once(&request) {
        Ok(forge_ci::worker::WorkerOutcome::Busy { total }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "busy": true, "slots": total, "ran": false })
                );
            } else {
                println!(
                    "ci-worker: busy {}/{} \u{2014} nothing was run",
                    total, total
                );
            }
            // 6, not 1 — matches `ci-exec`'s own "checked, said no, did
            // nothing" reading: a dispatcher (or the operator's own retry
            // loop) reads this as "ask again shortly", not as an incident.
            CommandOutcome::refused()
        }
        Ok(forge_ci::worker::WorkerOutcome::Idle { considered }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "ran": false, "idle": true, "considered": considered })
                );
            } else {
                println!(
                    "ci-worker: nothing to run ({considered} candidate(s) considered, none \
                     claimable)."
                );
            }
            CommandOutcome::ok()
        }
        Ok(forge_ci::worker::WorkerOutcome::ClaimedButCouldNotRun { job_id, reason }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "ran": false, "job_id": job_id, "note": reason })
                );
            } else {
                println!("ci-worker: claimed {job_id} but could not run it: {reason}");
            }
            CommandOutcome::refused()
        }
        Ok(forge_ci::worker::WorkerOutcome::Ran {
            job_id,
            sha,
            step_id,
            report,
        }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ran": true,
                        "job_id": job_id,
                        "conclusion": report.conclusion_label(),
                        "sha": sha,
                        "step": step_id,
                        "exit_code": report.exit_code,
                        "slot": report.slot,
                        "duration_secs": report.duration_secs,
                        "log": report.log.as_ref().map(|p| p.display().to_string()),
                        "log_note": report.log_note,
                        "outcome": report.outcome,
                    })
                );
            } else {
                println!(
                    "ci-worker: ran {job_id} ({step_id} at {}) \u{2014} conclusion={} \
                     duration={}s",
                    &sha[..sha.len().min(12)],
                    report.conclusion_label(),
                    report.duration_secs,
                );
            }
            CommandOutcome::ok()
        }
        Err(why) => {
            eprintln!("Error: {}", why);
            CommandOutcome::failed()
        }
    }
}

/// This node's id, or `None` after printing why the peer-ack commands cannot
/// run without one. Every `refs/forge/<node-id>/...` write needs a namespace
/// to write into (§2), so a caller with no key cannot participate — unlike
/// `claim`/`select-next`, which fall back to a bare agent name, there is no
/// meaningful fallback for a *namespace*.
fn node_id_or_refuse(key_path: &std::path::Path) -> Option<String> {
    match forge_core::node::load(key_path) {
        Ok(Some(identity)) => Some(identity.id),
        Ok(None) => {
            println!(
                "This node has no key at {}. The peer-ack claim protocol needs a node id to \
                 name its own ref namespace — run `forgectl node init` first.",
                key_path.display()
            );
            None
        }
        Err(why) => {
            println!(
                "Could not read this node's key at {}: {why}",
                key_path.display()
            );
            None
        }
    }
}

/// This node's full identity, or `None` after printing why `pair`/`join`
/// cannot run without one — both need a key of their own to admit or be
/// admitted with, not just an id to write a namespace under.
fn node_identity_or_refuse(key_path: &std::path::Path) -> Option<forge_core::node::NodeIdentity> {
    match forge_core::node::load(key_path) {
        Ok(Some(identity)) => Some(identity),
        Ok(None) => {
            println!(
                "This node has no key at {}. Run `forgectl node init` first — pairing needs a \
                 key of this node's own.",
                key_path.display()
            );
            None
        }
        Err(why) => {
            println!(
                "Could not read this node's key at {}: {why}",
                key_path.display()
            );
            None
        }
    }
}

/// Where this node's own `authorized_keys` lives: always `--authorized-keys`,
/// with **no default**.
///
/// Deliberately not `~/.ssh/authorized_keys` when the flag is absent: a
/// default there means one missing `--authorized-keys` silently rewrites the
/// real file sshd reads on this host, for every human and every other tool
/// with a line in it, and the failure mode is not a loud error — it is a
/// managed block quietly appended to somebody's actual credentials file.
/// Forcing the flag every time is the whole of "the operator says where this
/// goes", the same reason a bootstrap seed cannot be treated as the roster.
fn resolve_authorized_keys_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    explicit.ok_or_else(|| {
        "--authorized-keys is required: this writes a forced-command block into a real \
         authorized_keys file, so nothing here guesses which one."
            .to_string()
    })
}

/// Parse repeated `--peer <node-id>=<path>` flags into [`forge_core::claim_ack::Peer`]s.
fn parse_peers(raw: &[String]) -> Result<Vec<forge_core::claim_ack::Peer>, String> {
    raw.iter()
        .map(|spec| {
            let (node_id, path) = spec.split_once('=').ok_or_else(|| {
                format!("--peer {spec:?} is not `<node-id>=<path>` (missing `=`)")
            })?;
            if node_id.is_empty() || path.is_empty() {
                return Err(format!(
                    "--peer {spec:?} is not `<node-id>=<path>` (empty node id or path)"
                ));
            }
            Ok(forge_core::claim_ack::Peer {
                node_id: node_id.to_string(),
                store: std::path::PathBuf::from(path),
            })
        })
        .collect()
}

/// The comment ssh-keygen stamps into the key, so an operator reading
/// `authorized_keys` on a peer can tell which node a line is.
///
/// The node label when the operator set one, and the hostname otherwise. Both
/// are labels, not identity: the id is the fingerprint, and this string is
/// never read back by anything.
fn init_comment(config: &forge_core::config::Config) -> String {
    let label = config.node_label.value.trim();
    if !label.is_empty() {
        return format!("forgectl node {}", label);
    }
    match std::env::var("HOSTNAME") {
        Ok(host) if !host.trim().is_empty() => format!("forgectl node {}", host.trim()),
        _ => "forgectl node".to_string(),
    }
}

/// Print this node's identity, and say what each line is for.
fn print_node_identity(
    config: &forge_core::config::Config,
    identity: &forge_core::node::NodeIdentity,
) {
    println!("Node id:      {}", identity.id);
    println!("Fingerprint:  {}", identity.openssh_fingerprint);
    let label = config.node_label.value.trim();
    if label.is_empty() {
        println!("Label:        (none) \u{2014} set node.label in the global config; it is an alias, never the id");
    } else {
        println!(
            "Label:        {} (an alias, from {}; the id above is the identity)",
            label,
            config.node_label.layer.describe(config)
        );
    }
    println!("Private key:  {}", identity.key_path.display());
    println!("Public key:   {}", identity.public_key);
    println!("  That line is what goes in a peer's authorized_keys.");
    println!(
        "  Peer traffic presents it as: {}",
        forge_core::node::ssh_command(&identity.key_path)
    );
    println!("  Plan and CI commits from this node are signed with it.");
    println!("  {}", forge_core::node::SIGNING_IS_ATTRIBUTION);
    print_caller_line(config);
}

/// The agent id this process would claim under, and where its two halves came
/// from.
fn print_caller_line(config: &forge_core::config::Config) {
    let caller = forge_core::node::caller_identity(config);
    println!("Agent id:     {}", caller.id);
    println!("  name half:  {} \u{2014} {}", caller.name, caller.origin());
}

/// Everything `forgectl ci-exec` needs, off the command line and the node's own
/// config — and nothing off the plan.
///
/// A struct rather than nine arguments because the whole point of the command
/// is the shape of its input: `(sha, step, image)` plus the directories this
/// node keeps scratch in. `forge_ci::exec::CiExec` takes every path
/// explicitly, so the defaults filled in here are what a *local* caller gets
/// and not something the executor discovers for itself.
pub struct CiExecArgs {
    pub sha: String,
    pub step: String,
    pub image: Option<String>,
    pub repo: Option<PathBuf>,
    pub slots: usize,
    pub log_root: Option<PathBuf>,
    pub work_root: Option<PathBuf>,
    pub slot_dir: Option<PathBuf>,
    pub json: bool,
}

/// Read a step definition from a file, or from stdin when `path` is `-`.
fn read_step_definition(path: &str) -> Result<String, String> {
    if path == "-" {
        use std::io::Read;
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| format!("cannot read the step definition from stdin: {}", e))?;
        return Ok(text);
    }
    std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {}", path, e))
}

/// Run one step at one sha, holding no plan state.
///
/// `db_flag` is whether the caller typed `--db`. It is refused rather than
/// ignored: this command has no plan access by design, so a caller who named a
/// plan store believes something about it that is not true, and silently doing
/// the right thing would leave them believing it.
fn run_ci_exec(
    config: &forge_core::config::Config,
    args: &CiExecArgs,
    db_flag: bool,
    now: u64,
) -> CommandOutcome {
    if db_flag {
        eprintln!(
            "ci-exec takes no --db: it is given a sha, a step and an image, and reads no plan. \
             Drop the flag; if you meant to record the result against a feature, that is \
             `forgectl run-ci <id>`."
        );
        return CommandOutcome::refused();
    }
    if args.slots == 0 {
        eprintln!("--slots 0 means this node runs nothing; pass at least 1.");
        return CommandOutcome::refused();
    }

    let definition = match read_step_definition(&args.step) {
        Ok(text) => text,
        Err(why) => {
            eprintln!("{}", why);
            return CommandOutcome::refused();
        }
    };
    let step = match forge_ci::exec::parse_step_yaml(&definition) {
        Ok(step) => step,
        Err(why) => {
            eprintln!("{}", why);
            return CommandOutcome::refused();
        }
    };

    let node_root = forge_ci::log::node_root(config);
    let repo = args
        .repo
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let log_root = args
        .log_root
        .clone()
        .unwrap_or_else(|| forge_ci::log::log_root(config));
    let work_root = args
        .work_root
        .clone()
        .unwrap_or_else(|| node_root.join("ci-exec"));
    let slot_dir = args
        .slot_dir
        .clone()
        .unwrap_or_else(|| node_root.join("slots"));

    let request = forge_ci::exec::CiExec {
        repo: &repo,
        sha: &args.sha,
        step: &step,
        image: args.image.as_deref(),
        log_root: &log_root,
        work_root: &work_root,
        slot_dir: &slot_dir,
        slots: args.slots,
        now,
    };

    match forge_ci::exec::ci_exec(&request) {
        Ok(forge_ci::exec::CiExecResult::Busy { total }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "busy": true, "slots": total, "ran": false })
                );
            } else {
                println!("ci-exec: busy {}/{} — nothing was run", total, total);
            }
            // 6 and not 1: the node checked, said no, and did nothing — no
            // worktree, no log, no slot held. A dispatcher reads this as "ask
            // another node", which is a normal branch and not an incident.
            CommandOutcome::refused()
        }
        Ok(forge_ci::exec::CiExecResult::Ran(report)) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ran": true,
                        "conclusion": report.conclusion_label(),
                        "sha": args.sha,
                        "step": step.id,
                        "image": args.image,
                        "exit_code": report.exit_code,
                        "slot": report.slot,
                        "duration_secs": report.duration_secs,
                        "log": report.log.as_ref().map(|p| p.display().to_string()),
                        "log_note": report.log_note,
                        "cleaned_up": report.cleaned_up,
                        "cleanup_note": report.cleanup_note,
                        "outcome": report.outcome,
                    })
                );
            } else {
                println!(
                    "ci-exec: conclusion={} step={} sha={} slot={} exit={} duration={}s{}{}{}",
                    report.conclusion_label(),
                    step.id,
                    args.sha,
                    report.slot,
                    match report.exit_code {
                        Some(code) => code.to_string(),
                        None => "none".to_string(),
                    },
                    report.duration_secs,
                    match &report.log {
                        Some(path) => format!(" log={}", path.display()),
                        None => String::new(),
                    },
                    match &report.log_note {
                        Some(note) => format!(" ({})", note),
                        None => String::new(),
                    },
                    match &report.cleanup_note {
                        Some(note) => format!(" cleanup: {}", note),
                        None => String::new(),
                    },
                );
            }
            // A step that ran answered the question it was asked, so a red
            // conclusion is still exit 0 with the verdict on stdout — the same
            // reading `run-ci` makes of a failing gate. See the table in
            // `forge_core::exit`.
            CommandOutcome::ok()
        }
        Err(why) => {
            eprintln!("{}", why);
            // The refusals this can carry — a prompt step handed to forgectl,
            // a sha git does not have — are all "checked, and no", and none of
            // them ran anything.
            CommandOutcome::refused()
        }
    }
}

/// The `forgectl ci` group. Never returns a dirty outcome from either arm: neither
/// touches the plan, so there is nothing for the caller to save.
fn run_ci_command(db: &Database, command: CiCommands, now: u64) -> CommandOutcome {
    let root = forge_ci::log::log_root(db.config());
    match command {
        CiCommands::Grep { pattern, json } => {
            let report = match forge_ci::log::grep(&root, &pattern) {
                Ok(report) => report,
                Err(why) => {
                    eprintln!("Error: {}", why);
                    return CommandOutcome::failed();
                }
            };
            let rendered = if json {
                print_json(&grep_json(&root, &pattern, &report))
            } else {
                for line in grep_lines(&root, &pattern, &report) {
                    println!("{}", line);
                }
                CommandOutcome::ok()
            };
            // A search that could not open a partition is not an empty search,
            // and a script has no other way to tell the two apart.
            if !report.unreadable.is_empty() {
                return CommandOutcome::failed();
            }
            rendered
        }

        CiCommands::Prune { dry_run } => {
            match forge_ci::log::prune(&root, db, now, dry_run) {
                Ok(report) => {
                    for line in report.lines() {
                        println!("{}", line);
                    }
                    CommandOutcome::ok()
                }
                // The report travels with the failure: this command deletes
                // directories oldest first, so what it managed before it
                // stopped is the half that cannot be undone and has to be
                // printed.
                Err(failure) => {
                    for line in failure.lines() {
                        println!("{}", line);
                    }
                    CommandOutcome::failed()
                }
            }
        }
    }
}

/// Render `value` on stdout, reporting whether it got there.
///
/// The failure goes to stderr and the status, not to stdout: `--json` output
/// is redirected into a file or piped into a parser, and an `Error:` line
/// where the JSON should be, behind a zero exit, is a truncated document the
/// caller has no way to notice. Same shape, and same fix, as `export`.
fn print_json(value: &serde_json::Value) -> CommandOutcome {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{}", text);
            CommandOutcome::ok()
        }
        Err(e) => {
            eprintln!("Failed to render JSON: {}", e);
            CommandOutcome::failed()
        }
    }
}

/// Root groups in dependency order — the spine both `show-waterfall` and
/// `show-plan` render. Roots are groups no other group lists as a child;
/// ordering is a topological walk over `depends_on`. Returns the cycle as an
/// error rather than looping, since a cycle is a real plan defect and audits
/// are what should report it.
fn ordered_root_groups(db: &Database) -> Result<Vec<String>, String> {
    // Archived groups are not part of the plan tree, and they are taken out of
    // *both* halves of this. Out of the roots for the obvious reason: the plan
    // views are about open work. Out of the containment set for a less obvious
    // one — a group is archived only once everything beneath it is done, but
    // an empty subgroup is vacuously done, so an archived group can still be
    // the only thing naming a live group as a child. Leaving it in the set
    // would make that live group contained by something nobody renders, and it
    // would disappear from the plan entirely.
    let contained: HashSet<String> = db
        .groups
        .iter()
        .filter(|(id, _)| !db.group_archived(id))
        .flat_map(|(_, g)| {
            g.children.iter().filter_map(|c| match c {
                GroupChild::Group(gid) => Some(gid.clone()),
                GroupChild::Feature(_) => None,
            })
        })
        .collect();
    let roots: Vec<String> = db
        .groups
        .keys()
        .filter(|id| !contained.contains(*id) && !db.group_archived(id))
        .cloned()
        .collect();

    fn visit(
        group_id: &str,
        groups: &HashMap<String, Group>,
        visited: &mut HashSet<String>,
        in_stack: &mut HashSet<String>,
        sorted: &mut Vec<String>,
    ) -> Result<(), String> {
        // in_stack is checked *before* visited, deliberately. The other order
        // — which show-waterfall shipped with — lets the visited check
        // short-circuit a revisit before in_stack can flag it, making the
        // cycle branch unreachable: it terminated, but silently emitted an
        // order that ignored the cycle instead of reporting it.
        if in_stack.contains(group_id) {
            return Err(format!("cycle detected involving group {}", group_id));
        }
        if !visited.insert(group_id.to_string()) {
            return Ok(());
        }
        in_stack.insert(group_id.to_string());
        if let Some(group) = groups.get(group_id) {
            for dep in &group.depends_on {
                visit(dep, groups, visited, in_stack, sorted)?;
            }
        }
        in_stack.remove(group_id);
        sorted.push(group_id.to_string());
        Ok(())
    }

    let mut sorted = Vec::new();
    let mut visited = HashSet::new();
    let mut in_stack = HashSet::new();
    let mut ordered_roots: Vec<String> = roots.clone();
    ordered_roots.sort();
    for gid in &ordered_roots {
        visit(gid, &db.groups, &mut visited, &mut in_stack, &mut sorted)?;
    }
    // And out of the walk's output as well, not just its starting points. A
    // live group is allowed to `depends_on` a finished phase — that is the
    // normal shape of a plan — and the walk visits a dependency before the
    // group that names it, so filtering the roots alone puts every archived
    // group a live one depends on straight back into the list. `show-plan`
    // then renders it from its stub, with the id for a name and nothing for a
    // goal, which is a placeholder printed to a human where a real phase used
    // to be. The cycle check above still sees the whole graph, archived edges
    // included, which is the reason this happens here and not inside `visit`.
    sorted.retain(|id| !db.group_archived(id));
    Ok(sorted)
}

/// Render one group and its children, recursively. Shared by both plan views.
fn print_group_tree(db: &Database, group_id: &str, depth: usize, now: u64) {
    let indent = "  ".repeat(depth);
    let Some(group) = db.groups.get(group_id) else {
        return;
    };
    let blocked = db.group_blocked(group_id);
    let status = if db.group_complete(group_id) {
        "DONE"
    } else if !blocked.is_empty() {
        "BLOCKED"
    } else {
        "OPEN"
    };
    println!(
        "{}{} [{}] {}",
        indent,
        group.name,
        status,
        truncate_problem(&group.goal, 110)
    );
    if !blocked.is_empty() {
        println!("{}  blocked by: {}", indent, blocked.join(", "));
    }
    for child in &group.children {
        match child {
            GroupChild::Feature(fid) => {
                let Some(f) = db.features.get(fid) else {
                    println!("{}  ? {} [missing]", indent, fid);
                    continue;
                };
                // An archived child is named and nothing more. Its record is a
                // stub until somebody reads its file, so risk and problem
                // would print as `0` and blank — and this line is the reason
                // `? <id> [missing]` above stopped firing for merged children,
                // which is what it used to do when they left the map.
                if db.feature_archived(fid) {
                    println!(
                        "{}  \u{2713} {} [archived {}]",
                        indent,
                        fid,
                        f.archived_at.map(month_label).unwrap_or_default()
                    );
                    continue;
                }
                println!(
                    "{}  {}",
                    indent,
                    plan_feature_line(db, fid, f, blocked.is_empty(), now)
                );
            }
            GroupChild::Group(gid) => {
                if db.group_archived(gid) {
                    let at = db.groups.get(gid).and_then(|g| g.archived_at);
                    println!(
                        "{}  {} [ARCHIVED {}]",
                        indent,
                        gid,
                        at.map(month_label).unwrap_or_default()
                    );
                    continue;
                }
                print_group_tree(db, gid, depth + 1, now)
            }
        }
    }
}

/// One feature's row in a plan view: readiness marker, status, risk, problem,
/// what it is still waiting on, and who holds it.
///
/// Lifted out of [`print_group_tree`] so that the ungrouped listing below
/// cannot drift from the grouped tree above it. It drifted once already, and
/// in exactly the direction that hurt: the claim was rendered only inside the
/// group walk, so a feature in no group — which is where every newly added
/// feature starts, and where all three of the features worked in parallel on
/// 2026-08-24 sat — showed its holder nowhere but `show-feature`.
///
/// `group_open` is whether the containing group is itself unblocked; a feature
/// with every dependency closed is still waiting if the group around it is
/// not. Ungrouped features pass `true`, having no group to be blocked by.
fn plan_feature_line(db: &Database, fid: &str, f: &Feature, group_open: bool, now: u64) -> String {
    let deps_closed = db.feature_deps_closed(fid);
    let marker = if f.status.is_done() {
        "\u{2713}"
    } else if deps_closed && group_open {
        "\u{2192}"
    } else {
        "\u{b7}"
    };
    let mut suffix = String::new();
    if !f.dependencies.is_empty() {
        let unmet: Vec<&str> = f
            .dependencies
            .iter()
            .filter(|d| !db.features.get(*d).is_some_and(|x| x.status.is_done()))
            .map(|d| d.as_str())
            .collect();
        if !unmet.is_empty() {
            suffix = format!("  needs: {}", unmet.join(", "));
        }
    }
    if let Some(line) = claim_line(&claim_state(f, now)) {
        suffix.push_str(&format!("  {}", line));
    }
    format!(
        "{} {} [{}] risk={} \u{2014} {}{}",
        marker,
        fid,
        f.status,
        f.risk,
        truncate_problem(&f.problem, 72),
        suffix
    )
}

/// What the ledger says about the feature a worktree is checked out for, as
/// the tail of its `worktree-status` row.
///
/// A worktree is the most expensive evidence there is that somebody means to
/// work a feature, and until now this listing reported git's opinion of it —
/// clean, dirty, detached — while saying nothing about the ledger's. The two
/// disagreeing is the exact failure this feature exists for: on 2026-08-24
/// three worktrees stood on three feature branches that the plan showed as
/// unclaimed, so a second session or a `workctl` loop would have handed the
/// same work out again. `unclaimed` is spelled out rather than left blank
/// because a blank column reads as "nothing to report" — which is the
/// opposite of what it means here.
///
/// `feature_id` is whatever the caller resolved from the branch name, `"?"`
/// included: a worktree on a branch no feature names has no claim state to
/// report, and saying so beats printing a state for a feature that is not
/// there.
///
/// A finished feature's worktree is reported as finished rather than as
/// unclaimed, and that is not a nicety. `claim` refuses merged and wontfix
/// work outright — `<id> is <status> — finished work cannot be claimed.`,
/// exit 6 — so the UNCLAIMED line would be handing the operator a command
/// this same binary rejects, and not on a rare row: a worktree outlives the
/// merge that finished its feature, which is the whole reason
/// `cleanup-worktrees` exists at all. Counting those rows as unclaimed also
/// costs the string its meaning, since "a worktree exists but nobody claimed
/// it" is the state criterion 5 exists to make visible.
fn worktree_claim_note(db: &Database, feature_id: &str, now: u64) -> String {
    let Some(f) = db.features.get(feature_id) else {
        return "claim=? (no feature has this branch)".to_string();
    };
    if f.status.is_done() {
        return format!(
            "{} \u{2014} finished; leftover worktree, forgectl cleanup-worktrees",
            f.status
        );
    }
    match claim_line(&claim_state(f, now)) {
        Some(line) => line,
        None => format!(
            "UNCLAIMED \u{2014} nobody holds it; forgectl claim {}",
            feature_id
        ),
    }
}

/// Every live feature no group contains, in id order.
///
/// Containment is read off the groups rather than off the feature, because
/// that is where the plan records it: `parallel_group` is a scheduling hint
/// and says nothing about the tree. Archived work is kept out by the
/// `feature_archived` filter below and by nothing else — an archived group is
/// no help, because it loads as a stub with an empty `children`
/// (`Group::archived_stub`) and so contains nothing as far as this scan can
/// see. Without that filter every archived feature would be listed here as
/// loose work.
fn ungrouped_features(db: &Database) -> Vec<&str> {
    let contained: HashSet<&str> = db
        .groups
        .values()
        .flat_map(|g| {
            g.children.iter().filter_map(|c| match c {
                GroupChild::Feature(fid) => Some(fid.as_str()),
                GroupChild::Group(_) => None,
            })
        })
        .collect();
    let mut loose: Vec<&str> = db
        .features
        .keys()
        .map(|id| id.as_str())
        .filter(|id| !contained.contains(id) && !db.feature_archived(id))
        .collect();
    loose.sort_unstable();
    loose
}

/// Prose flattened onto a single row: every control character becomes a space.
///
/// The same treatment `plan::printable` gives a commit subject, and for the
/// same reason. Listings print one entity per row and hang columns off the end
/// of the text — `show-ready`'s `(risk=N)`, `list-features`' `deps=[…]`, the
/// tree's markers — while a problem statement pasted out of an editor arrives
/// carrying the newlines it was wrapped in. Left alone, one such statement
/// splits its row in two and those columns land against a line that names no
/// feature. `show-feature` prints the stored text untouched and stays the way
/// to read a statement as it was written.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// First N characters of a problem statement, on one line, for listings where
/// the full text would drown the structure.
fn truncate_problem(s: &str, max: usize) -> String {
    let flat = one_line(s);
    if flat.chars().count() <= max {
        return flat;
    }
    let kept: String = flat.chars().take(max).collect();
    format!("{}\u{2026}", kept)
}

/// Print the caller's capabilities and what each one gates. Lives outside
/// `execute_command` because the granted set comes from the environment, not
/// the database, and `execute_command` only ever sees the database.
fn print_capabilities(granted: &[Capability], agent: Option<&str>, raw: Option<&str>) {
    match agent {
        Some(name) if !name.is_empty() => println!("Caller: agent '{}'", name),
        _ => println!("Caller: no identity supplied"),
    }
    println!("{}", caps_env_line(raw));
    println!();
    for cap in ALL_CAPS {
        println!(
            "  {} {:<7} {}",
            held_marker(granted, *cap),
            cap.as_str(),
            cap.summary()
        );
        for line in wrap_commands(&cap.commands(), 14, 88) {
            println!("{}", line);
        }
    }
    println!();
    println!("Grant more with FORGECTL_CAPS=spec,plan,replan,gate (or FORGECTL_CAPS=all).");
}

/// Answer `show-capabilities`, wherever the word was typed.
///
/// The granted set is a fact about the process's environment rather than about
/// the plan, which is why `run()` answers this one before the store is even
/// located: "what am I allowed to do?" should still answer in a repository
/// whose store is missing or unreadable. That short-circuit used to be the
/// *only* handling, and `execute_command`'s arm was
/// `unreachable!("show-capabilities is handled by main")` — true of `run()`
/// and false of `run_shell`, which dispatches whatever the prompt parses. So
/// typing the word at the prompt, a word the shell's own help advertises,
/// aborted the process and took every unsaved mutation in the session with it.
///
/// Reading `$FORGECTL_CAPS` again here, rather than threading the parsed set
/// down through ninety dispatch arms that have no use for it, is not a
/// shortcut: the environment is where the value lives, nothing this process
/// does can change it, and both callers therefore get one answer from one
/// implementation.
fn show_capabilities(agent: Option<&str>) -> CommandOutcome {
    let raw = std::env::var("FORGECTL_CAPS").ok();
    match parse_caps(raw.as_deref()) {
        Ok(granted) => {
            print_capabilities(&granted, agent, raw.as_deref());
            CommandOutcome::ok()
        }
        // `run()` exits 2 on this same parse long before dispatch, so this is
        // the shell's case alone. Reporting the reason beats reporting a grant
        // list computed from a value that did not parse.
        Err(e) => {
            println!("{}", e);
            CommandOutcome::refused()
        }
    }
}

// --- Shell ---

/// The `help` the shell prints, derived from the clap parser it feeds every
/// line to rather than written out beside it.
///
/// [`command_name`] makes the general argument — a second hand-maintained copy
/// of the command surface drifts out of sync the first time anything is added
/// or renamed — and this copy had already drifted: eleven commands the shell
/// parses perfectly well — `show-plan`, `set-criteria`, `set-test-plan`,
/// `capture`, `check-clean`, `tree-status`, `set-ci-command`,
/// `show-ci-command`, `set-default-branch`, `show-default-branch` and
/// `import` — were missing from the hand-maintained list, and `adhoc-start`
/// was advertised with a `--branch` flag it has never taken. A reader has no
/// way to tell an unlisted command from an unsupported one, so the omissions
/// read as "the shell cannot do that".
///
/// Only the required arguments are spelled out; everything optional collapses
/// into `[opts]`. clap renders the full list on demand and the shell hands
/// `add-feature --help` straight back to it, so a fifteen-option line here
/// would cost the scannability the list exists for. The indentation is load
/// bearing: an indented line is a command and nothing else is, which is what
/// lets `tests/shell_commands.rs` type this list back into a session.
fn shell_help() -> String {
    let mut out = String::from("Commands:\n");
    for line in shell_command_lines() {
        out.push_str("  ");
        out.push_str(&line);
        out.push('\n');
    }
    out.push('\n');
    out.push_str("'exit' or 'quit' ends the session. '<command> --help' lists the options\n");
    out.push_str("collapsed into [opts] above, and '--db' is supplied for you.\n");
    // The family description comes off `Capability`, not out of a third
    // hand-written sentence about the same boundary: this one said
    // "dependencies, nesting, parallelism, bump", and `group-add-child` —
    // nesting — has never needed `replan`.
    out.push_str("The 'replan' capability covers commands that\n");
    out.push_str(Capability::Replan.summary());
    out.push_str(".\nRun show-capabilities for the full list and the ones you hold.\n");
    out
}

/// One line per command the shell's parser accepts, in the order the
/// [`Commands`] enum declares them — which is already grouped the way the old
/// list was grouped, so nothing had to be re-sorted to keep it readable.
fn shell_command_lines() -> Vec<String> {
    // `build` is what fills in the value names and propagates the global
    // `--db`/`--trunk` down; an unbuilt `Command` reports neither, and the
    // hints would come out as bare `<>` slots.
    let mut cli = <Cli as clap::CommandFactory>::command();
    cli.build();
    let mut lines = Vec::new();
    collect_shell_commands(&cli, "", &mut lines);
    lines
}

/// Walk `parent`'s subcommands into `out`, recursing through the ones that are
/// themselves groups of subcommands so that `ci` contributes `ci grep` and
/// `ci prune` rather than a `ci` a reader cannot type on its own.
fn collect_shell_commands(parent: &clap::Command, prefix: &str, out: &mut Vec<String>) {
    for sub in parent.get_subcommands() {
        // clap generates a `help` subcommand under every command that has
        // any, and it mirrors all of its siblings — walking into it would
        // list the whole surface a second time as `help <command>`. The shell
        // answers the bare word `help` itself, and the trailer below says so.
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        let path = format!("{}{}", prefix, sub.get_name());
        if sub.get_subcommands().next().is_some() {
            collect_shell_commands(sub, &format!("{} ", path), out);
        } else {
            out.push(format!("{}{}", path, shell_arg_hint(sub)));
        }
    }
}

/// What to write after a command's name: every argument it cannot run without,
/// then `[opts]` if it takes anything else.
///
/// The global flags are skipped rather than shown as options, because the
/// shell supplies `--db` itself on every line and re-injects the `--trunk` the
/// session was started with; offering them back would invite a reader to
/// re-type the one thing the session is holding steady for them.
fn shell_arg_hint(sub: &clap::Command) -> String {
    let mut hint = String::new();
    let mut has_options = false;
    for arg in sub.get_arguments() {
        // `--help` and `--version` are clap's, on every command, and saying
        // so ninety times over would make `[opts]` mean nothing: with them
        // counted, even `list-features` — which takes nothing at all —
        // advertised options.
        if arg.is_hide_set()
            || arg.is_global_set()
            || matches!(arg.get_id().as_str(), "help" | "version")
        {
            continue;
        }
        if !arg.is_required_set() {
            has_options = true;
            continue;
        }
        hint.push(' ');
        if let Some(long) = arg.get_long() {
            hint.push_str("--");
            hint.push_str(long);
            hint.push(' ');
        }
        hint.push('<');
        hint.push_str(&arg_value_name(arg));
        hint.push('>');
    }
    if has_options {
        hint.push_str(" [opts]");
    }
    hint
}

/// The placeholder clap itself prints for `arg`'s value, so the shell's list
/// and `<command> --help` name the same slot. The fallback is what clap would
/// have derived anyway, and only fires if this is ever called on an unbuilt
/// command.
fn arg_value_name(arg: &clap::Arg) -> String {
    match arg.get_value_names().and_then(|names| names.first()) {
        Some(name) => name.to_string(),
        None => arg.get_id().as_str().to_uppercase(),
    }
}

/// Run the interactive shell, and hand back the exit code the process owes.
///
/// **Why a shell has an exit code at all.** It reads commands from stdin, and
/// stdin is not always a human: `forgectl shell < script` is a caller that checks
/// status like any other, and it is the one shape in which a *series* of
/// mutations can be lost. A single mutating `forgectl` invocation now exits
/// non-zero the moment its save fails, but the shell must not — the session
/// keeps a `Database` in memory, and killing it on a refusal would throw away
/// every earlier mutation that did land alongside the one that did not. So the
/// shell says so on the spot, keeps going, and remembers.
///
/// What is remembered is the *last* failed save and nothing else, deliberately.
/// A refusal that a later command's save resolves — the ordinary shape, since
/// a save writes the whole projection and not just the last command's part of
/// it — leaves nothing owed, so the code is cleared on every successful save.
/// What survives to the exit code is only an unsaved mutation still sitting in
/// memory when the session ends, which is exactly the thing a scripted caller
/// needs to hear about.
fn run_shell(
    db: &mut Database,
    db_path: &Path,
    granted: &[Capability],
    agent: Option<&str>,
) -> i32 {
    println!("forgectl shell. Type 'help' for commands, 'exit' to quit.");
    // Every line is re-parsed as a fresh argv, so a `--trunk` given to `forgectl
    // --trunk x shell` has to be handed back in or the REPL silently drops it
    // after the first command. Only the flag layer is re-injected: the file and
    // environment layers are resolved again by nobody here, because the loop
    // reuses the database — and its configuration — that was loaded once.
    let trunk_flag: Vec<String> = match db.config().trunk.layer {
        forge_core::config::Layer::Flag => {
            vec!["--trunk".to_string(), db.config().trunk.value.clone()]
        }
        _ => Vec::new(),
    };
    let stdin = std::io::stdin();
    let mut line = String::new();
    let mut unsaved = 0;
    loop {
        print!("> ");
        if let Err(e) = std::io::Write::flush(&mut std::io::stdout()) {
            eprintln!("I/O error: {}", e);
            break;
        }
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "exit" || trimmed == "quit" {
                    break;
                }
                if trimmed == "help" {
                    print!("{}", shell_help());
                    continue;
                }
                let args = match shlex::split(trimmed) {
                    Some(args) => args,
                    None => {
                        println!("Invalid quoting");
                        continue;
                    }
                };
                match Cli::try_parse_from(
                    std::iter::once("forgectl".to_string())
                        .chain(["--db".to_string(), db_path.display().to_string()])
                        .chain(trunk_flag.clone())
                        .chain(args),
                ) {
                    Ok(cli) => {
                        // The shell inherits the process's capabilities: entering it
                        // is not an escape hatch around the gate.
                        if let Err(msg) = check_capability(&cli.command, granted, agent) {
                            println!("{}", msg);
                            continue;
                        }
                        let outcome = execute_command(db, cli.command, agent, now_secs());
                        // A refusal inside the shell is reported on the line
                        // that caused it and nowhere else. The session's exit
                        // code answers one question — "is anything still only
                        // in memory?" — and folding "and by the way, four
                        // commands ago one was refused" into that number would
                        // make a scripted caller retry a session in which
                        // nothing was lost.
                        if outcome.is_dirty() {
                            match db.save(db_path) {
                                Ok(()) => unsaved = 0,
                                Err(e) => {
                                    // On stdout, where the rest of this
                                    // session's conversation is: the command
                                    // above has just printed that it did
                                    // something, and a contradiction of that
                                    // printed to a different stream is a
                                    // contradiction a human can miss entirely.
                                    println!("Failed to save: {}", e);
                                    println!(
                                        "That change is in this session's memory only. \
                                         It is NOT on disk."
                                    );
                                    unsaved = db.last_save_outcome().failure_exit_code();
                                }
                            }
                        }
                    }
                    Err(e) => println!("{}", e),
                }
            }
            Err(e) => {
                eprintln!("I/O error: {}", e);
                break;
            }
        }
    }
    unsaved
}

// --- Entry point ---

/// Parse an export envelope and write it to `db_path`. Pure enough to unit
/// test: no stdin, no process exit, just `Result`.
///
/// Only an exact `SCHEMA_VERSION` match is accepted. This exists specifically
/// for the case a schema bump makes the on-disk database unreadable — export
/// on the old binary, rebuild, import on the new one — so a version mismatch
/// here means the export itself is stale, not that migration was skipped.
fn import_database(db_path: &Path, raw: &str, force: bool) -> Result<(usize, usize, u32), String> {
    // `is_managed`, not `exists()`: the store is a directory now, and a
    // directory that merely exists is not a plan. Bootstrapping leaves an
    // empty checkout for a moment, and `git worktree add` will happily be
    // pointed at one — refusing to import into either would refuse the exact
    // case this command is for. What must not be overwritten is a real plan,
    // and `<P>/plan.yaml` being a regular file is what says there is one.
    if forge_core::plan::is_managed(db_path) && !force {
        return Err(format!(
            "{} already holds a plan. Re-run with --force to overwrite it.",
            db_path.display()
        ));
    }

    let envelope: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("not valid JSON: {}", e))?;

    let version = envelope
        .get("schema_version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| {
            "no `schema_version` field — this doesn't look like `forgectl export` output."
                .to_string()
        })? as u32;

    // A version mismatch is not refused outright: an export taken on the
    // binary just rebuilt from is exactly the case this exists for, and it is
    // often importable anyway — a field-removal bump (like dropping
    // compliance) leaves extra JSON keys that serde simply ignores, and a
    // field-addition bump is importable too as long as the new field carries
    // `#[serde(default)]`. Whether it actually succeeds is left to
    // deserialization below; the caller is told the version differed either
    // way, since that is worth knowing even on success.
    let db_value = envelope.get("db").cloned().ok_or_else(|| {
        "no `db` field — this doesn't look like `forgectl export` output.".to_string()
    })?;
    let db: Database = serde_json::from_value(db_value).map_err(|e| {
        if version != SCHEMA_VERSION {
            format!(
                "export is schema v{} and this forgectl is v{} — that mismatch is \
                 likely why this failed: {}",
                version, SCHEMA_VERSION, e
            )
        } else {
            format!("export parsed as JSON but not as a database: {}", e)
        }
    })?;

    let counts = (db.features.len(), db.groups.len(), version);
    // `--force` has to mean what its own refusal message says it means:
    // *overwrite* the plan, not merge the export into it. A database built by
    // `serde_json` never loaded anything, so it knows of no file on disk and
    // its save computes no deletions — every feature and group already in the
    // store would survive an import of an export that deliberately omits them.
    // On the one command that exists for disaster recovery that is the wrong
    // way round: restoring a backup taken after a feature was deleted brought
    // the feature back. Adopting the store as this database's baseline first
    // is what makes the deletions honest.
    db.adopt_store_baseline(db_path)
        .map_err(|e| format!("failed to read {}: {}", db_path.display(), e))?;
    db.save(db_path)
        .map_err(|e| format!("failed to write {}: {}", db_path.display(), e))?;
    Ok(counts)
}

/// Restore a database previously produced by `export`, from `source` (a file
/// path) or stdin if `source` is `None`, and hand back the line to print.
///
/// Split out of [`run_import`] so that the same work is reachable from
/// `execute_command` too. `run_import` exits on failure, which is right for a
/// one-shot invocation and fatal inside `forgectl shell` — every mutation the
/// session had not saved yet would go with the process.
fn import_from(db_path: &Path, source: Option<&Path>, force: bool) -> Result<String, String> {
    let raw = match source {
        Some(p) => std::fs::read_to_string(p)
            .map_err(|e| format!("failed to read {}: {}", p.display(), e))?,
        None => {
            let mut buf = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
                .map_err(|e| format!("failed to read stdin: {}", e))?;
            buf
        }
    };

    let (features, groups, version) = import_database(db_path, &raw, force)?;
    if version != SCHEMA_VERSION {
        eprintln!(
            "Note: export was schema v{}, this forgectl is v{} \u{2014} imported anyway; \
             re-check the plan if anything looks off.",
            version, SCHEMA_VERSION
        );
    }
    Ok(format!(
        "Imported {} feature(s), {} group(s) into {}.",
        features,
        groups,
        db_path.display()
    ))
}

/// `import` as the command line runs it. Exits the process directly: it runs
/// before a normal `Database` even exists, so there is nothing to hand back.
fn run_import(db_path: &Path, source: Option<&Path>, force: bool) {
    match import_from(db_path, source, force) {
        Ok(msg) => println!("{}", msg),
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }
}

/// Parse argv and run one command (or the interactive shell).
///
/// `src/main.rs` is a thin wrapper around this, so the CLI has a single
/// implementation and its tests build once.
pub fn run() {
    // Before anything else, and on stderr: several consumers parse this
    // binary's stdout (the plugin's Stop hook, `export` redirected to a file,
    // scripts capturing `show-default-branch`), so the banner must never
    // land there.
    forge_core::print_version_banner("forgectl", env!("CARGO_PKG_VERSION"));
    let cli = Cli::parse();
    // Ahead of capability parsing and config resolution both — neither is
    // meaningful for a forced ssh command reached from wherever sshd happens
    // to start it (rarely a git repo, and never necessarily this project's
    // own checkout): `--node`/`--repo` are the whole of its input, the same
    // reasoning that puts `CiExec` ahead of a `Database` load, just earlier
    // still, since this command reads no plan config either.
    if let Commands::GitServe { node, repo } = &cli.command {
        std::process::exit(run_git_serve(node, repo));
    }
    // Same reasoning, same place: git invokes this from wherever the merge
    // happens to be running, reads no `--db`/config of ours, and its whole
    // argument list is git's own `%O %A %B %L %P` — nothing here is a plan
    // config concept the resolution below would even know how to apply.
    if let Commands::PlanMergeDriver {
        ancestor,
        current,
        other,
        marker_size,
        path,
    } = &cli.command
    {
        std::process::exit(run_plan_merge_driver(
            ancestor,
            current,
            other,
            marker_size,
            path,
        ));
    }
    let raw_caps = std::env::var("FORGECTL_CAPS").ok();
    let granted = match parse_caps(raw_caps.as_deref()) {
        Ok(caps) => caps,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(2);
        }
    };
    // Resolved before the store is located, because `plan_path` is one of the
    // keys it answers: `--db` and `$FORGECTL_DB` are its flag and environment
    // layers, and `.forgectl.yaml` may name it too. Exit 2 is the code
    // `parse_caps` already uses for bad input, and it fires before anything is
    // read or written, so a misplaced key leaves no plan store behind exactly
    // as a refused capability does.
    let flags = forge_core::config::Overrides {
        trunk: cli.trunk.clone(),
        plan_path: cli.db.clone(),
    };
    let config = match forge_core::config::resolve_from_process(&flags) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(2);
        }
    };
    // Who this process is, as one string: `<node-id>/<agent-name>` on a node
    // that has run `node init`, and the bare agent-name where it has not.
    //
    // `$FORGECTL_AGENT` is the environment layer of the `agent_name` key
    // rather than a one-off read, so a global `agent_name:` is this node's
    // default and the variable still wins. What changed with §7 is the case
    // where *neither* names anything: the name half is a per-process nonce, so
    // two anonymous sessions are two callers. It used to be the literal
    // `unidentified` for both, which meant the second was handed the feature
    // the first had just claimed — see `node::caller_identity`. Nothing here
    // creates a key, so a checkout that has never run `node init` still gets an
    // id, minus the node half; what it does not get back is the old shared
    // literal, so an unnamed caller cannot reach its own earlier claim either.
    let caller = forge_core::node::caller_identity(&config);
    let agent = Some(caller.id.clone());
    // Checked before the database is loaded: a refused command must not create
    // or touch the plan store, so that a capability-less caller leaves no
    // trace — no bootstrap, no commit, no store where there was none.
    if let Err(msg) = check_capability(&cli.command, &granted, agent.as_deref()) {
        eprintln!("{}", msg);
        std::process::exit(3);
    }

    // Answered before the database is touched: "what am I allowed to do?" is a
    // question about the environment, and it should still answer on a repo whose
    // database is missing or unreadable.
    if matches!(cli.command, Commands::ShowCapabilities) {
        // Its outcome is honoured the way the dispatch tail below honours
        // every other one, even though the only non-zero code it can produce
        // needs a `$FORGECTL_CAPS` that `parse_caps` above already refused.
        let outcome = show_capabilities(agent.as_deref());
        if !outcome.succeeded() {
            std::process::exit(outcome.exit_code());
        }
        return;
    }
    // Handled before the normal load: importing is exactly how a database that
    // the running binary cannot read (a schema mismatch, most often) gets
    // recovered, so it must not depend on that load having already succeeded.
    if let Commands::Import { path, force } = &cli.command {
        run_import(&resolve_db_path(&config), path.as_deref(), *force);
        return;
    }

    // Answered before the store is located, and that is the whole feature:
    // `ci-exec` is specified as `(sha, step, image) -> conclusion` with no plan
    // access, so a node that has never held this project's plan can be
    // dispatched to over ssh. Putting the arm here rather than in
    // `execute_command` is what makes "reads no plan" a property of the code
    // and not a promise in a doc comment.
    if let Commands::CiExec {
        sha,
        step,
        image,
        repo,
        slots,
        log_root,
        work_root,
        slot_dir,
        json,
    } = &cli.command
    {
        let args = CiExecArgs {
            sha: sha.clone(),
            step: step.clone(),
            image: image.clone(),
            repo: repo.clone(),
            slots: *slots,
            log_root: log_root.clone(),
            work_root: work_root.clone(),
            slot_dir: slot_dir.clone(),
            json: *json,
        };
        let outcome = run_ci_exec(&config, &args, cli.db.is_some(), now_secs());
        if !outcome.succeeded() {
            std::process::exit(outcome.exit_code());
        }
        return;
    }

    let db_path = resolve_db_path(&config);
    // Answered before the load, like import above: a hook asking "is this repo
    // forge-managed?" must not first get "No plan found" on stderr and then an
    // answer computed against an empty plan. no-database *is* the answer.
    //
    // The oracle is `is_managed` — `<P>/plan.yaml` is a regular file — and not
    // `db_path.exists()`, and the difference is load-bearing rather than
    // pedantic. The store is a directory now, so `exists()` is true of any
    // stray or half-built directory sitting at the sibling path, which would
    // send this down the *applicable* branch and report a dirty trunk: exit 1
    // instead of exit 128. The Stop hook reads that as stranded work and
    // refuses to end the session, in every repository on the machine that
    // happens to have a directory there. "Not forge-managed" has to be the
    // answer whenever there is no plan to be managed by.
    if let Commands::TreeStatus { porcelain, json } = &cli.command {
        if !forge_core::plan::is_managed(&db_path) {
            let report = TreeReport {
                // Criterion 6's canary: with no store at all, the answer is
                // still the configured trunk rather than a hardcoded "main".
                trunk: config.trunk.value.clone(),
                branch: forge_git::git_current_branch(),
                dirty: Vec::new(),
                not_applicable: Some(NotApplicable::NoDatabase),
            };
            // The one place that still exits from inside: this runs before
            // the database is loaded, so there is no dispatch to hand an
            // outcome back to and nothing in memory that an exit could lose.
            std::process::exit(print_tree_report(&report, *porcelain, *json).exit_code());
        }
    }
    if !forge_core::plan::is_managed(&db_path) {
        eprintln!(
            "No plan found at {} — starting from an empty one.",
            db_path.display()
        );
    }
    // A missing store already loads as an empty database, so any error here
    // means the store exists and cannot be read. Continuing would hand back an
    // empty database that the next mutating command would save straight over
    // the top of the user's real one.
    let mut db = match Database::load_with_config(&db_path, config) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Error: {}", e);
            eprintln!(
                "Refusing to continue: proceeding would overwrite {} with an empty database.",
                db_path.display()
            );
            std::process::exit(1);
        }
    };

    if matches!(cli.command, Commands::Shell) {
        let code = run_shell(&mut db, &db_path, &granted, agent.as_deref());
        if code != 0 {
            std::process::exit(code);
        }
    } else {
        // Computed once here rather than re-read per command: every arm in
        // one dispatch should agree on who's asking and what time it is.
        let now = now_secs();
        let outcome = execute_command(&mut db, cli.command, agent.as_deref(), now);
        if outcome.is_dirty() {
            // The command reported what it did; this says whether any of it
            // survived the process. Exiting rather than falling off the end is
            // the entire point — the mutation is in memory only, and the
            // process is one statement from throwing that memory away.
            if let Err(e) = db.save(&db_path) {
                eprintln!("Failed to save: {}", e);
                std::process::exit(db.last_save_outcome().failure_exit_code());
            }
        }
        // Reported after the save and not instead of it: an operation can both
        // fail and leave work worth keeping, and losing that work would be the
        // worse of the two outcomes. Only once it is on disk does the process
        // say that what the caller asked for did not happen — until now it said
        // nothing at all, and every caller read the silence as success.
        if !outcome.succeeded() {
            std::process::exit(outcome.exit_code());
        }
    }
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::config::{Layer, ProjectConfig, Resolved};

    fn make_feature(id: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id),
            status: FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()],
            test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 5,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            ci_run_id: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        }
    }

    /// A feature `check_merge_ready` accepts outright, for tests that exercise
    /// what `merge-feature` does once readiness is no longer in question.
    fn make_mergeable_feature(id: &str) -> Feature {
        let mut f = make_feature(id);
        f.status = FeatureStatus::Qa;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.branch_behind = false;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.ci_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        f
    }

    fn make_group(id: &str) -> Group {
        Group {
            archived_at: None,
            id: id.to_string(),
            name: format!("Group {}", id),
            goal: format!("goal {}", id),
            children: Vec::new(),
            depends_on: Vec::new(),
            completion: CompletionRule::AllChildrenDone,
            parallelizable: true,
            serialization_reason: None,
            parallel_groups: Vec::new(),
            scout_feature_id: None,
        }
    }

    /// A fresh, unique parent directory per test, so each store gets its own.
    ///
    /// The store itself is a directory (`<parent>/.forgectl.plan`) with its
    /// bare repo as a sibling (`.forgectl.plan.git`), so removing the parent
    /// on the way out takes both halves with it. Giving every test its own
    /// parent is what keeps the ones that run in parallel from bootstrapping
    /// on top of each other.
    fn import_test_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "forgectl-import-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(".forgectl.plan")
    }

    #[test]
    fn export_then_import_round_trips_a_feature_and_group() {
        let path = import_test_path("round-trip");

        let mut db = Database::new();
        db.add_feature(make_feature("x"));
        let mut g = make_group("g");
        g.children.push(GroupChild::Feature("x".to_string()));
        db.add_group(g);

        let envelope = serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &db });
        let raw = serde_json::to_string(&envelope).unwrap();

        let (features, groups, version) = import_database(&path, &raw, false).unwrap();
        assert_eq!((features, groups, version), (1, 1, SCHEMA_VERSION));

        let loaded = Database::load(&path).unwrap();
        assert_eq!(loaded.features.len(), 1);
        assert_eq!(loaded.features["x"].problem, "problem x");
        assert_eq!(loaded.groups.len(), 1);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn import_refuses_an_existing_file_without_force() {
        let path = import_test_path("existing");
        // An existing *store*, since that is what a plan path names now: the
        // refusal is about not overwriting somebody's plan, and a save into a
        // stray regular file is not a thing that can happen any more.
        Database::new().save(&path).unwrap();

        let db = Database::new();
        let envelope = serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &db });
        let raw = serde_json::to_string(&envelope).unwrap();

        let err = import_database(&path, &raw, false).unwrap_err();
        assert!(err.contains("--force"), "{}", err);

        // --force clears the same refusal.
        assert!(import_database(&path, &raw, true).is_ok());

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The exact shape of this session's own compliance-removal bump: an
    /// older export carries keys (`compliance_verdict`, `compliance_head_sha`,
    /// a top-level `compliance_command`) the current `Feature`/`Database` no
    /// longer have fields for. Extra JSON keys are ignored by serde_json by
    /// default, so this must succeed without special-casing.
    #[test]
    fn import_tolerates_json_from_a_field_removal_bump() {
        let path = import_test_path("field-removal");

        let raw = r#"{
            "schema_version": 999,
            "db": {
                "features": {
                    "x": {
                        "id": "x", "problem": "problem x", "branch_name": "feature/x",
                        "status": "Proposed", "acceptance_criteria": [], "test_plan": [],
                        "agent_handoff": "", "dependencies": [], "parallel_safe": false,
                        "parallel_group": null, "kind": "Feature", "risk": 5,
                        "expected_touchpoints": [], "test_surfaces": [],
                        "branch_sha": null, "draft": true, "mergeable": false, "branch_behind": false,
                        "adhoc": false, "bumped_now": false,
                        "ci_checks_green": false, "ci_tests_collected": 0, "ci_tests_executed": 0,
                        "compliance_verdict": "None", "compliance_head_sha": null,
                        "review_verdict": "None", "review_head_sha": null,
                        "spec_quality": null, "ci_output": null
                    }
                },
                "groups": {},
                "compliance_command": ""
            }
        }"#;

        let (features, _, version) = import_database(&path, raw, false).unwrap();
        assert_eq!(features, 1);
        assert_eq!(
            version, 999,
            "the reported version should be the export's, not this binary's"
        );

        let loaded = Database::load(&path).unwrap();
        assert_eq!(loaded.features["x"].problem, "problem x");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The other half of the same bump shape: fields this binary has that an
    /// older export doesn't. `#[serde(default)]` on `claimed_by`/`claimed_at`/
    /// `ci_head_sha`/`ci_run_id` is what makes this succeed instead of failing
    /// to parse.
    #[test]
    fn import_defaults_fields_missing_from_an_older_export() {
        let path = import_test_path("field-addition");

        let raw = r#"{
            "schema_version": 1,
            "db": {
                "features": {
                    "x": {
                        "id": "x", "problem": "problem x", "branch_name": "feature/x",
                        "status": "Proposed", "acceptance_criteria": [], "test_plan": [],
                        "agent_handoff": "", "dependencies": [], "parallel_safe": false,
                        "parallel_group": null, "kind": "Feature", "risk": 5,
                        "expected_touchpoints": [], "test_surfaces": [],
                        "branch_sha": null, "draft": true, "mergeable": false, "branch_behind": false,
                        "adhoc": false, "bumped_now": false,
                        "ci_checks_green": false, "ci_tests_collected": 0, "ci_tests_executed": 0,
                        "review_verdict": "None", "review_head_sha": null,
                        "spec_quality": null, "ci_output": null
                    }
                },
                "groups": {}
            }
        }"#;

        let (features, _, _) = import_database(&path, raw, false).unwrap();
        assert_eq!(features, 1);

        let loaded = Database::load(&path).unwrap();
        assert_eq!(loaded.features["x"].claimed_by, None);
        assert_eq!(loaded.features["x"].claimed_at, None);
        assert_eq!(loaded.features["x"].ci_head_sha, None);
        assert_eq!(loaded.features["x"].ci_run_id, None);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// `--force` says "overwrite it", and it has to mean it.
    ///
    /// The regression it guards is the one that matters most on this command,
    /// because `import` is the disaster-recovery hatch: a database built from
    /// a JSON envelope has never read the store, so its save used to compute
    /// no deletions at all and every entity already on disk survived. Restoring
    /// a backup taken *after* a feature was deleted brought that feature back,
    /// silently, while the command printed a success line and the refusal it
    /// had just been forced past promised an overwrite.
    ///
    /// All three trees are asserted, because they are removed by three
    /// different halves of the projection: an active feature, a group, and a
    /// feature filed under `archive/<YYYY>/<MM>/` — the last one being the
    /// tree a merged-then-deleted feature actually lives in.
    #[test]
    fn import_force_replaces_the_plan_rather_than_merging_into_it() {
        let path = import_test_path("force-replaces");

        let mut full = Database::new();
        full.add_feature(make_feature("a"));
        full.add_feature(make_feature("b"));
        let mut archived = make_feature("gone");
        archived.status = FeatureStatus::Merged;
        full.add_feature(archived);
        full.add_group(make_group("g"));
        full.save(&path).unwrap();
        let archived_file = find_one_archived(&path);

        let mut smaller = Database::new();
        smaller.add_feature(make_feature("a"));
        let envelope = serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &smaller });
        let raw = serde_json::to_string(&envelope).unwrap();

        import_database(&path, &raw, true).unwrap();

        let loaded = Database::load(&path).unwrap();
        let ids: Vec<&String> = loaded.features.keys().collect();
        assert_eq!(ids, vec!["a"], "the import merged instead of replacing");
        assert!(
            loaded.groups.is_empty(),
            "a group the export omits survived"
        );
        assert!(
            !path.join("features/b.yaml").exists(),
            "features/b.yaml survived a replace"
        );
        assert!(
            !archived_file.exists(),
            "{} survived a replace",
            archived_file.display()
        );

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The same replacement, on the half of the ledger that is not committed.
    ///
    /// `local.json` holds the flows, vendors, sandbox and remediation counts —
    /// collections that are fields of `Database` and therefore travel in the
    /// export like everything else — and it is written by a per-entry merge
    /// against what is on disk, so a baseline that knows of no entry keeps
    /// every entry. That is the right answer for an ordinary save and the wrong
    /// one for a replace: the import would leave behind a vendor registration
    /// the restored backup never had.
    #[test]
    fn import_force_replaces_the_node_local_state_too() {
        let path = import_test_path("force-replaces-local");

        let mut full = Database::new();
        full.remediation_attempts.insert("stale".to_string(), 3);
        full.save(&path).unwrap();
        assert_eq!(Database::load(&path).unwrap().remediation_attempts.len(), 1);

        let envelope =
            serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &Database::new() });
        let raw = serde_json::to_string(&envelope).unwrap();
        import_database(&path, &raw, true).unwrap();

        assert!(
            Database::load(&path)
                .unwrap()
                .remediation_attempts
                .is_empty(),
            "node-local state the imported export does not contain survived the replace"
        );

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The single file under `archive/<YYYY>/<MM>/features/`, whatever month
    /// the run happens to fall in.
    fn find_one_archived(store: &Path) -> PathBuf {
        let mut found = Vec::new();
        let mut stack = vec![store.join("archive")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    found.push(path);
                }
            }
        }
        assert_eq!(
            found.len(),
            1,
            "expected exactly one archived file: {found:?}"
        );
        found.pop().unwrap()
    }

    #[test]
    fn import_rejects_a_payload_missing_the_db_field() {
        let path = import_test_path("no-db-field");
        let err = import_database(&path, r#"{"schema_version": 1}"#, false).unwrap_err();
        assert!(err.contains("`db` field"), "{}", err);
    }

    #[test]
    fn import_rejects_invalid_json() {
        let path = import_test_path("bad-json");
        let err = import_database(&path, "not json at all", false).unwrap_err();
        assert!(err.contains("not valid JSON"), "{}", err);
    }

    /// The shell's help is the second place this project writes down its
    /// command surface, and the first — the clap parser it feeds every line
    /// to — is the one that decides what actually works. While the second was
    /// hand-maintained it drifted, and the drift all ran one way: eleven
    /// commands that parse perfectly well at the prompt were missing from the
    /// list, and a reader has no way to tell an unlisted command from an
    /// unsupported one.
    #[test]
    fn the_shell_help_lists_every_command_the_parser_accepts() {
        let mut cli = <Cli as clap::CommandFactory>::command();
        cli.build();
        let help = shell_help();
        let listed: HashSet<&str> = help
            .lines()
            .filter_map(|line| line.strip_prefix("  "))
            .filter_map(|entry| entry.split_whitespace().next())
            .collect();
        for sub in cli.get_subcommands() {
            // clap generates this one and it mirrors every sibling; the shell
            // answers the bare word `help` itself, and says so in the trailer.
            if sub.get_name() == "help" {
                continue;
            }
            assert!(
                listed.contains(sub.get_name()),
                "`{}` parses at the prompt but the help does not name it:\n{}",
                sub.get_name(),
                help
            );
        }
    }

    /// The argument hints drift too, and had: the old list advertised
    /// `adhoc-start <id> --branch <branch>`, a flag that command has never
    /// taken — its second argument is positional, so the advertised line was
    /// one the shell's own parser would have rejected.
    #[test]
    fn the_shell_help_spells_out_the_arguments_a_command_cannot_run_without() {
        let lines = shell_command_lines();
        let listed = |name: &str| -> String {
            lines
                .iter()
                .find(|line| line.split_whitespace().next() == Some(name))
                .unwrap_or_else(|| panic!("{} is not listed at all:\n{:#?}", name, lines))
                .clone()
        };
        assert_eq!(listed("adhoc-start"), "adhoc-start <ID> <BRANCH>");
        assert_eq!(
            listed("add-dependency"),
            "add-dependency <FEATURE> --depends-on <DEPENDS_ON>"
        );
        assert_eq!(
            listed("add-feature"),
            "add-feature <ID> <PROBLEM> <BRANCH_NAME> [opts]"
        );
        // `[opts]` stands for the arguments a command can do without, so a
        // command that has none must not carry it. clap's `--help` is on every
        // subcommand, and counting it had even `list-features` — which takes
        // nothing at all — advertising options.
        assert_eq!(listed("list-features"), "list-features");
    }

    /// `shell` typed at a shell prompt. The arm was `unreachable!("shell is
    /// handled by main")`, which is true of `run()` — it starts the session
    /// ahead of dispatch, because `run_shell` needs the store path and the
    /// granted set — and false of the session itself, which dispatches every
    /// line it parses.
    ///
    /// The thing under test is that the arm *returns*. The code it returns
    /// with is pinned as the arm's declared answer under the table in
    /// [`forge_core::exit`] — asked to do something, did not do it — and not
    /// because a caller branches on it: `run_shell` reads `is_dirty()` and
    /// nothing else, so today no session's exit status can tell this refusal
    /// from a `show-plan`.
    #[test]
    fn a_shell_inside_a_shell_is_refused_rather_than_entered() {
        let mut db = Database::new();
        let outcome = execute_command(&mut db, Commands::Shell, None, 0);
        assert_eq!(outcome.exit_code(), EXIT_REFUSED);
        assert!(!outcome.is_dirty(), "refusing changes nothing");
    }

    /// Criteria gate merges, so there must be a way to set them after the
    /// feature exists. Repeated flags keep commas inside a criterion intact.
    #[test]
    fn cmd_set_criteria_updates_a_blocking_gate() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let dirty = execute_command(
            &mut db,
            Commands::SetCriteria {
                id: "a".to_string(),
                criteria: vec![
                    "returns Hello, <name>!".to_string(),
                    "handles an empty name".to_string(),
                ],
            },
            None,
            0,
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(db.features["a"].acceptance_criteria.len(), 2);
        assert_eq!(
            db.features["a"].acceptance_criteria[0], "returns Hello, <name>!",
            "a comma inside a criterion must survive"
        );
    }

    #[test]
    fn cmd_set_criteria_reports_a_missing_feature() {
        let mut db = Database::new();
        let dirty = execute_command(
            &mut db,
            Commands::SetCriteria {
                id: "nope".to_string(),
                criteria: vec!["x".to_string()],
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty);
    }

    #[test]
    fn cmd_set_test_plan_updates_the_feature() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let dirty = execute_command(
            &mut db,
            Commands::SetTestPlan {
                id: "a".to_string(),
                steps: vec!["unit, then integration".to_string()],
            },
            None,
            0,
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(db.features["a"].test_plan, vec!["unit, then integration"]);
    }

    #[test]
    fn cmd_add_dependency_rejects_cycle() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.dependencies = vec!["b".to_string()];
        db.add_feature(a);
        db.add_feature(make_feature("b"));
        let dirty = execute_command(
            &mut db,
            Commands::AddDependency {
                feature: "b".to_string(),
                depends_on: "a".to_string(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty);
        assert!(db.features["b"].dependencies.is_empty());
    }

    #[test]
    fn cmd_set_status_backward_rejected() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Qa;
        db.add_feature(a);
        let dirty = execute_command(
            &mut db,
            Commands::SetStatus {
                id: "a".to_string(),
                status: FeatureStatus::Coded,
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty);
        assert_eq!(db.features["a"].status, FeatureStatus::Qa);
    }

    /// Status is derived now; `set-status` is only a route to the one thing
    /// derivation can't decide on its own — that a feature is out of scope.
    #[test]
    fn cmd_set_status_rejects_everything_but_wontfix() {
        for status in [
            FeatureStatus::Proposed,
            FeatureStatus::Specced,
            FeatureStatus::InProgress,
            FeatureStatus::Coded,
            FeatureStatus::Qa,
            FeatureStatus::Merged,
        ] {
            let mut db = Database::new();
            let mut a = make_feature("a");
            a.status = FeatureStatus::Proposed;
            db.add_feature(a);
            let dirty = execute_command(
                &mut db,
                Commands::SetStatus {
                    id: "a".to_string(),
                    status,
                },
                None,
                0,
            )
            .is_dirty();
            assert!(!dirty, "{:?} must be rejected", status);
            assert_eq!(db.features["a"].status, FeatureStatus::Proposed);
        }
    }

    #[test]
    fn cmd_set_status_wontfix_still_works_from_any_non_terminal_status() {
        for status in [
            FeatureStatus::Proposed,
            FeatureStatus::Specced,
            FeatureStatus::InProgress,
            FeatureStatus::Coded,
            FeatureStatus::Qa,
        ] {
            let mut db = Database::new();
            let mut a = make_feature("a");
            a.status = status;
            db.add_feature(a);
            let dirty = execute_command(
                &mut db,
                Commands::SetStatus {
                    id: "a".to_string(),
                    status: FeatureStatus::Wontfix,
                },
                None,
                0,
            )
            .is_dirty();
            assert!(dirty, "wontfix from {:?} should be accepted", status);
            assert_eq!(db.features["a"].status, FeatureStatus::Wontfix);
        }
    }

    #[test]
    fn cmd_set_branch_resets_draft() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let _ = execute_command(
            &mut db,
            Commands::SetBranch {
                id: "a".to_string(),
                sha: "abc123".to_string(),
            },
            None,
            0,
        );
        assert!(!db.features["a"].draft);
    }

    #[test]
    fn cmd_set_ci_partial_update() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.ci_checks_green = true;
        a.ci_tests_executed = 5;
        db.add_feature(a);
        let _ = execute_command(
            &mut db,
            Commands::SetCi {
                id: "a".to_string(),
                green: None,
                collected: Some(10),
                executed: None,
            },
            None,
            0,
        );
        assert!(db.features["a"].ci_checks_green);
        assert_eq!(db.features["a"].ci_tests_collected, 10);
        assert_eq!(db.features["a"].ci_tests_executed, 5);
    }

    #[test]
    fn cmd_add_feature_invalid_risk() {
        let mut db = Database::new();
        let dirty = execute_command(
            &mut db,
            Commands::AddFeature {
                id: "a".to_string(),
                problem: "p".to_string(),
                branch_name: "b".to_string(),
                status: FeatureStatus::Proposed,
                acceptance_criteria: Vec::new(),
                test_plan: Vec::new(),
                agent_handoff: String::new(),
                kind: FeatureKind::Feature,
                risk: 0,
                touchpoints: Vec::new(),
                test_surfaces: Vec::new(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty);
        assert!(!db.features.contains_key("a"));
    }

    #[test]
    fn cmd_group_remove_feature() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut g = make_group("p1");
        g.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(g);
        let dirty = execute_command(
            &mut db,
            Commands::GroupRemoveFeature {
                group_id: "p1".to_string(),
                feature_id: "a".to_string(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(dirty);
        assert!(db.groups["p1"].children.is_empty());
    }

    #[test]
    fn cmd_group_add_child_then_show_group_lists_parent() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        db.add_group(make_group("r1"));
        let dirty = execute_command(
            &mut db,
            Commands::GroupAddChild {
                parent_id: "r1".to_string(),
                child_id: "p1".to_string(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(dirty);
        assert!(db.groups["r1"]
            .children
            .contains(&GroupChild::Group("p1".to_string())));
        // No stored back-pointer: the parent is derived, not a field on p1.
        assert_eq!(db.group_parents("p1"), vec!["r1".to_string()]);
    }

    #[test]
    fn cmd_group_remove_child() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        let mut r = make_group("r1");
        r.children = vec![GroupChild::Group("p1".to_string())];
        db.add_group(r);
        let dirty = execute_command(
            &mut db,
            Commands::GroupRemoveChild {
                parent_id: "r1".to_string(),
                child_id: "p1".to_string(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(dirty);
        assert!(!db.groups["r1"]
            .children
            .contains(&GroupChild::Group("p1".to_string())));
        assert!(db.group_parents("p1").is_empty());
    }

    #[test]
    fn cmd_set_parallel_safe() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let _ = execute_command(
            &mut db,
            Commands::SetParallelSafe {
                id: "a".to_string(),
                safe: true,
            },
            None,
            0,
        );
        assert!(db.features["a"].parallel_safe);
    }

    #[test]
    fn cmd_set_kind() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let _ = execute_command(
            &mut db,
            Commands::SetKind {
                id: "a".to_string(),
                kind: FeatureKind::DevScout,
            },
            None,
            0,
        );
        assert_eq!(db.features["a"].kind, FeatureKind::DevScout);
    }

    /// A problem statement that has gone false is the one spec field the tool
    /// could not correct, so `set-problem` exists to correct it in place —
    /// without disturbing anything else the spec says. Compared as serialized
    /// JSON rather than field by field, so a field added to `Feature` later is
    /// covered here without anyone having to remember this test.
    #[test]
    fn cmd_set_problem_replaces_the_text_and_leaves_every_other_field_alone() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let corrected = "the branch is gone, not merely stale";
        let mut expected = serde_json::to_value(&db.features["a"]).unwrap();
        expected["problem"] = serde_json::Value::String(corrected.to_string());

        let dirty = execute_command(
            &mut db,
            Commands::SetProblem {
                id: "a".to_string(),
                problem: corrected.to_string(),
            },
            None,
            0,
        )
        .is_dirty();

        assert!(dirty);
        assert_eq!(db.features["a"].problem, corrected);
        assert_eq!(
            serde_json::to_value(&db.features["a"]).unwrap(),
            expected,
            "set-problem changed a field other than the problem"
        );
    }

    /// A mistyped id must not read as a successful correction. Refusing it
    /// also has to leave the database clean: reporting a change that never
    /// happened would have the caller save a file for nothing, and would hide
    /// the typo behind a write that looks like success.
    #[test]
    fn cmd_set_problem_reports_a_missing_feature() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let dirty = execute_command(
            &mut db,
            Commands::SetProblem {
                id: "nope".to_string(),
                problem: "something true".to_string(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty);
        assert_eq!(
            db.features["a"].problem, "problem a",
            "an unknown id must not touch some other feature"
        );
    }

    /// A blank problem is worse than a stale one: nothing downstream can tell
    /// an emptied statement from work nobody has specified yet, so whitespace
    /// is not an escape hatch for deleting one.
    #[test]
    fn cmd_set_problem_rejects_an_empty_statement() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        for blank in ["", "   ", "\n\t "] {
            let dirty = execute_command(
                &mut db,
                Commands::SetProblem {
                    id: "a".to_string(),
                    problem: blank.to_string(),
                },
                None,
                0,
            )
            .is_dirty();
            assert!(!dirty, "a blank problem {:?} was accepted", blank);
            assert_eq!(
                db.features["a"].problem, "problem a",
                "a blank problem {:?} overwrote the real one",
                blank
            );
        }
    }

    /// A corrected statement is usually pasted, and a paste brings its
    /// surroundings with it. Storing the padding would put it in every listing
    /// and in the YAML the store keeps under review, so the text is trimmed on
    /// the way in rather than at each place that prints it.
    #[test]
    fn cmd_set_problem_stores_the_statement_trimmed() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let dirty = execute_command(
            &mut db,
            Commands::SetProblem {
                id: "a".to_string(),
                problem: "  the branch is gone, not merely stale\n".to_string(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(
            db.features["a"].problem,
            "the branch is gone, not merely stale"
        );
    }

    /// `add-feature` is the other way a problem statement enters the store, so
    /// the rule `set-problem` enforces has to hold here too — otherwise the
    /// state `set-problem` refuses to create is creatable one command earlier,
    /// and `set-problem` is the only thing standing between the plan and it.
    #[test]
    fn cmd_add_feature_rejects_a_blank_problem() {
        let mut db = Database::new();
        for blank in ["", "   ", "\n\t "] {
            let dirty = execute_command(
                &mut db,
                Commands::AddFeature {
                    id: "a".to_string(),
                    problem: blank.to_string(),
                    branch_name: "feature/a".to_string(),
                    status: FeatureStatus::Proposed,
                    acceptance_criteria: Vec::new(),
                    test_plan: Vec::new(),
                    agent_handoff: String::new(),
                    kind: FeatureKind::Feature,
                    risk: 5,
                    touchpoints: Vec::new(),
                    test_surfaces: Vec::new(),
                },
                None,
                0,
            )
            .is_dirty();
            assert!(!dirty, "a blank problem {:?} was accepted", blank);
            assert!(
                !db.features.contains_key("a"),
                "a blank problem {:?} still created the feature",
                blank
            );
        }
    }

    /// And `capture -m` is the third: it files the message as the new
    /// feature's problem statement. Refused before `capture` reaches git —
    /// which is what this test relies on, since it runs in whatever checkout
    /// the suite happens to be in.
    #[test]
    fn cmd_capture_rejects_a_blank_message() {
        let mut db = Database::new();
        let dirty = execute_command(
            &mut db,
            Commands::Capture {
                id: "a".to_string(),
                message: Some("   ".to_string()),
                push: false,
                dry_run: false,
                pathspecs: Vec::new(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty, "a blank capture message was accepted");
        assert!(
            db.features.is_empty(),
            "a refused capture must not file a feature"
        );
    }

    /// Listings print one feature per row and hang columns off the end of the
    /// problem statement, so a statement carrying the newlines it was pasted
    /// with would split its row and leave `(risk=N)` against a line naming no
    /// feature. `show-feature` still prints the stored text as written.
    #[test]
    fn a_multi_line_problem_is_flattened_for_one_line_listings() {
        assert_eq!(
            one_line("line one is here\nline two breaks the row"),
            "line one is here line two breaks the row"
        );
        assert_eq!(
            truncate_problem("first\nsecond", 72),
            "first second",
            "a listing must not be handed a newline"
        );
        assert_eq!(
            truncate_problem("abcdef\nghi", 8),
            "abcdef g\u{2026}",
            "flattening must not change where the text is cut"
        );
    }

    /// `show-capabilities` is the one place a caller is told what a capability
    /// buys them, and the plugin points agents at it by name. The list it
    /// prints is generated from the gate, so what is worth pinning is the
    /// generated list itself: the spec family is these nine setters and
    /// nothing else, so a setter that quietly changes family is a failure here
    /// rather than a surprise at the gate.
    #[test]
    fn the_spec_capability_lists_every_spec_setter_and_only_those() {
        let listed = Capability::Spec.commands();
        let listed: Vec<&str> = listed.iter().map(String::as_str).collect();
        assert_eq!(
            listed,
            vec![
                "set-criteria",
                "set-test-plan",
                "set-handoff",
                "set-problem",
                "set-kind",
                "set-risk",
                "set-spec-quality",
                "set-touchpoints",
                "set-test-surfaces",
            ]
        );
    }

    /// The kinds have to reach the operator from the parser itself. clap gets
    /// them from `FeatureKind::ALL`, so pin that the argument really carries
    /// that list and that every entry in it still parses — the failure this
    /// guards against is a kind added to the enum but left out of `ALL`,
    /// which would be unlistable and unparseable at once.
    #[test]
    fn kind_arguments_offer_every_kind_as_a_possible_value() {
        use clap::CommandFactory;
        let cli = Cli::command();
        let expected: Vec<String> = FeatureKind::ALL
            .iter()
            .map(|kind| kind.as_str().to_string())
            .collect();

        for (subcommand, argument) in [("set-kind", "kind"), ("add-feature", "kind")] {
            let sub = cli
                .get_subcommands()
                .find(|c| c.get_name() == subcommand)
                .unwrap_or_else(|| panic!("{} is missing", subcommand));
            let arg = sub
                .get_arguments()
                .find(|a| a.get_id() == argument)
                .unwrap_or_else(|| panic!("{} has no {} argument", subcommand, argument));
            let offered: Vec<String> = arg
                .get_possible_values()
                .iter()
                .map(|v| v.get_name().to_string())
                .collect();
            assert_eq!(
                offered, expected,
                "{} {} does not offer every kind",
                subcommand, argument
            );
        }

        for kind in FeatureKind::ALL {
            match Cli::try_parse_from(["forgectl", "set-kind", "a", kind.as_str()])
                .map(|c| c.command)
            {
                Ok(Commands::SetKind { kind: parsed, .. }) => assert_eq!(parsed, kind),
                other => panic!(
                    "set-kind rejected {}: {:?}",
                    kind,
                    other.map(|c| command_name(&c))
                ),
            }
        }
    }

    #[test]
    fn cmd_set_spec_quality() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let _ = execute_command(
            &mut db,
            Commands::SetSpecQuality {
                id: "a".to_string(),
                quality: Some("complete".to_string()),
            },
            None,
            0,
        );
        assert_eq!(db.features["a"].spec_quality.as_deref(), Some("complete"));
        let _ = execute_command(
            &mut db,
            Commands::SetSpecQuality {
                id: "a".to_string(),
                quality: None,
            },
            None,
            0,
        );
        assert!(db.features["a"].spec_quality.is_none());
    }

    /// A database standing in `repo`, configured the way `run()` configures
    /// one: by resolving the real layers from inside the working tree. Returns
    /// it alongside the code repo root the setters will write into, which is
    /// git's own answer and may not be spelled the way `repo` is.
    fn db_in(repo: &Path) -> (Database, PathBuf) {
        let config = in_dir(repo, || {
            forge_core::config::resolve_from_process(&forge_core::config::Overrides::default())
                .expect("a repository with no configuration files resolves to the defaults")
        });
        let root = config
            .project_root
            .clone()
            .expect("a git working tree is a project root");
        let mut db = Database::new();
        db.set_config(config);
        (db, root)
    }

    /// Criterion 5, at the command level: the setting goes into the committed
    /// file at the code repo root, and the database it used to live in is left
    /// alone — which is what lets a second host reading the same repository get
    /// the same answer.
    #[test]
    fn set_default_branch_writes_the_project_file_and_not_the_database() {
        let _guard = lock_cwd();
        let repo = init_repo("forgectl-lib-set-default-branch-test");
        let (mut db, root) = db_in(&repo);

        in_dir(&repo, || {
            let _ = execute_command(
                &mut db,
                Commands::SetDefaultBranch {
                    branch: "master".to_string(),
                },
                None,
                0,
            );
        });

        assert_eq!(
            db.default_branch, "",
            "the setter must not write the plan store's copy"
        );
        let written = ProjectConfig::load(&root)
            .expect("the file it just wrote must parse")
            .expect("the file must exist");
        assert_eq!(written.trunk, "master");

        // And the next invocation — on this host or any other clone — reads it
        // back out of the file rather than out of anybody's ledger.
        let reread = in_dir(&repo, || {
            forge_core::config::resolve_from_process(&forge_core::config::Overrides::default())
                .unwrap()
        });
        assert_eq!(reread.trunk.value, "master");
        assert_eq!(reread.trunk.layer, Layer::Project);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn set_ci_command_writes_the_project_file() {
        let _guard = lock_cwd();
        let repo = init_repo("forgectl-lib-set-ci-command-test");
        let (mut db, root) = db_in(&repo);

        in_dir(&repo, || {
            let _ = execute_command(
                &mut db,
                Commands::SetCiCommand {
                    command: "docker run --rm -v .:/w -w /w myimage ci.sh".to_string(),
                },
                None,
                0,
            );
        });

        assert_eq!(db.ci_command, "");
        let written = ProjectConfig::load(&root).unwrap().unwrap();
        assert_eq!(
            written.ci.command,
            "docker run --rm -v .:/w -w /w myimage ci.sh"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The migration, and the only reason either setter still reports a dirty
    /// database: the value it just wrote into the file supersedes the copy in
    /// the plan store, so that copy is deleted — once, and only when there was
    /// one to delete.
    #[test]
    fn setting_a_value_clears_the_deprecated_copy_in_the_plan_store() {
        let _guard = lock_cwd();
        let repo = init_repo("forgectl-lib-config-migration-test");
        let (mut db, _root) = db_in(&repo);
        db.default_branch = "old".to_string();

        let dirty = in_dir(&repo, || {
            execute_command(
                &mut db,
                Commands::SetDefaultBranch {
                    branch: "new".to_string(),
                },
                None,
                0,
            )
            .is_dirty()
        });
        assert!(dirty, "the store has a stale copy to clear, so it is dirty");
        assert_eq!(db.default_branch, "");
        assert_eq!(db.effective_default_branch(), "new");

        // The second time there is nothing left to migrate, so the command
        // touches the file and leaves the store entirely alone.
        let dirty = in_dir(&repo, || {
            execute_command(
                &mut db,
                Commands::SetDefaultBranch {
                    branch: "newer".to_string(),
                },
                None,
                0,
            )
            .is_dirty()
        });
        assert!(!dirty, "nothing in the store changed, so nothing to save");

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The sentence `show-default-branch` and `show-ci-command` put on stderr,
    /// one per layer. Pinned here rather than by capturing a subprocess,
    /// because the wording is the whole product of the function.
    #[test]
    fn a_shown_value_says_which_layer_it_came_from() {
        let config = forge_core::config::Config {
            project_file: Some(PathBuf::from("/w/.forgectl.yaml")),
            global_file: Some(PathBuf::from("/h/.config/forgectl/config.yaml")),
            ..Default::default()
        };

        assert_eq!(
            provenance(&TRUNK_KEY, "master", Layer::Flag, &config),
            "trunk 'master' came from the --trunk flag."
        );
        assert_eq!(
            provenance(&TRUNK_KEY, "master", Layer::Env, &config),
            "trunk 'master' came from $FORGECTL_TRUNK."
        );
        assert_eq!(
            provenance(&TRUNK_KEY, "master", Layer::Project, &config),
            "trunk 'master' came from /w/.forgectl.yaml."
        );
        assert_eq!(
            provenance(&CI_COMMAND_KEY, "make", Layer::Global, &config),
            "ci.command 'make' came from /h/.config/forgectl/config.yaml."
        );
        assert_eq!(
            provenance(&TRUNK_KEY, "main", Layer::Default, &config),
            "trunk 'main' is the built-in default; no layer sets it."
        );

        // The deprecated layer is the one that has to say what to do about it,
        // and the command it prints has to be pasteable — which is why a CI
        // command full of spaces comes back quoted.
        assert_eq!(
            provenance(&TRUNK_KEY, "master", Layer::PlanStore, &config),
            "trunk 'master' came from plan.yaml in the plan store, which is deprecated. \
             Move it into .forgectl.yaml with: forgectl set-default-branch master"
        );
        assert!(provenance(
            &CI_COMMAND_KEY,
            "cargo test --workspace",
            Layer::PlanStore,
            &config
        )
        .ends_with("with: forgectl set-ci-command 'cargo test --workspace'"));
    }

    #[test]
    fn cmd_add_feature_rejects_duplicate() {
        let mut db = Database::new();
        let _ = execute_command(
            &mut db,
            Commands::AddFeature {
                id: "a".to_string(),
                problem: "p".to_string(),
                branch_name: "b".to_string(),
                status: FeatureStatus::Proposed,
                acceptance_criteria: vec!["c".to_string()],
                test_plan: vec!["t".to_string()],
                agent_handoff: String::new(),
                kind: FeatureKind::Feature,
                risk: 5,
                touchpoints: Vec::new(),
                test_surfaces: Vec::new(),
            },
            None,
            0,
        );
        let dirty = execute_command(
            &mut db,
            Commands::AddFeature {
                id: "a".to_string(),
                problem: "p2".to_string(),
                branch_name: "b2".to_string(),
                status: FeatureStatus::Proposed,
                acceptance_criteria: vec!["c".to_string()],
                test_plan: vec!["t".to_string()],
                agent_handoff: String::new(),
                kind: FeatureKind::Feature,
                risk: 5,
                touchpoints: Vec::new(),
                test_surfaces: Vec::new(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty);
    }

    #[test]
    fn cmd_validate_feature_catches_missing_deps() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.dependencies = vec!["missing".to_string()];
        db.add_feature(a);
        let dirty = execute_command(
            &mut db,
            Commands::ValidateFeature {
                id: "a".to_string(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty);
    }

    #[test]
    fn cmd_bump_to_soonest() {
        let mut db = Database::new();
        db.add_group_simple("phase1", "P1");
        db.add_group_simple("phase2", "P2");
        db.add_group_simple("phase3", "P3");
        let mut f = make_feature("feat1");
        f.parallel_safe = true;
        f.risk = 3;
        db.add_feature(f);
        db.assign_feature("feat1", "phase3").unwrap();
        let result = db.bump_to_soonest("feat1");
        assert!(result.is_ok());
        assert!(result.unwrap().contains("phase1"));
    }

    #[test]
    fn cmd_bump_now() {
        let mut db = Database::new();
        let f = make_feature("feat1");
        db.add_feature(f);
        let result = db.bump_now("feat1");
        assert!(result.is_ok());
        assert!(db.features["feat1"].bumped_now);
    }

    #[test]
    fn cmd_select_batch_picks_bumped_now() {
        let mut db = Database::new();
        db.add_group_simple("phase1", "P1");
        let mut f = make_feature("feat1");
        f.parallel_safe = true;
        db.add_feature(f);
        db.assign_feature("feat1", "phase1").unwrap();
        db.bump_now("feat1").unwrap();
        let batch = db.select_batch(None, 0, 2);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0], "feat1");
    }

    // --- Claim/lease ---

    #[test]
    fn cmd_select_next_claim_advances_proposed_to_in_progress() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); // starts proposed, no branch
        let dirty = in_clean_trunk("forgectl-lib-select-next-claim-test", || {
            execute_command(
                &mut db,
                Commands::SelectNext {
                    allow_dirty: false,
                    claim: true,
                },
                Some("agent-1"),
                1_000,
            )
            .is_dirty()
        });
        assert!(dirty);
        assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));
        assert_eq!(db.features["a"].claimed_at, Some(1_000));
        assert_eq!(db.features["a"].status, FeatureStatus::InProgress);
    }

    #[test]
    fn cmd_select_next_claim_does_not_regress_a_coded_feature() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.status = FeatureStatus::Coded;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        db.add_feature(f);
        let dirty = in_clean_trunk("forgectl-lib-select-next-coded-test", || {
            execute_command(
                &mut db,
                Commands::SelectNext {
                    allow_dirty: false,
                    claim: true,
                },
                Some("agent-1"),
                1_000,
            )
            .is_dirty()
        });
        assert!(dirty);
        assert_eq!(
            db.features["a"].claimed_by.as_deref(),
            Some("agent-1"),
            "claiming still records who resumed it"
        );
        assert_eq!(
            db.features["a"].status,
            FeatureStatus::Coded,
            "resuming a feature already past in-progress must not regress its status"
        );
    }

    #[test]
    fn claim_feature_reports_the_expired_claim_it_displaced() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.claimed_by = Some("worker-race".to_string());
        f.claimed_at = Some(1_000);
        db.add_feature(f);
        // Far enough past the 4h lease that the claim is unambiguously dead.
        let displaced = claim_feature(&mut db, "a", "agent-2", 1_000 + 6 * 3600);
        assert!(
            matches!(displaced, Some(ClaimState::Expired { ref by, .. }) if by == "worker-race"),
            "taking over a dead claim must name who held it, got {:?}",
            displaced
        );
        assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-2"));
    }

    #[test]
    fn claim_feature_reports_nothing_when_the_caller_already_held_it() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        db.add_feature(f);
        assert!(
            claim_feature(&mut db, "a", "agent-1", 1_000 + 6 * 3600).is_none(),
            "refreshing your own lease is not a takeover and must not read as one"
        );
    }

    #[test]
    fn claim_feature_reports_nothing_when_the_feature_was_free() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(claim_feature(&mut db, "a", "agent-1", 1_000).is_none());
    }

    // --- claim / release-claim by id ---

    /// Criterion 2. The gap these commands close is that every existing way to
    /// take a feature picks the feature for you: `select-next` and
    /// `select-batch` take no id at all. So the thing worth asserting is not
    /// that *a* claim was recorded but that it landed on the id given, while
    /// the feature the selectors would have chosen instead stays free.
    #[test]
    fn cmd_claim_takes_the_feature_named_rather_than_the_one_next_in_line() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        assert_eq!(
            db.select_next(Some("agent-1"), 1_000).as_deref(),
            Some("a"),
            "fixture assumption: the selectors would have handed out `a`"
        );

        let outcome = execute_command(
            &mut db,
            Commands::Claim {
                id: "b".to_string(),
            },
            Some("agent-1"),
            1_000,
        );
        assert!(outcome.is_dirty(), "the claim has to reach the store");
        assert_eq!(db.features["b"].claimed_by.as_deref(), Some("agent-1"));
        assert_eq!(db.features["b"].claimed_at, Some(1_000));
        assert_eq!(db.features["b"].status, FeatureStatus::InProgress);
        assert_eq!(
            db.features["a"].claimed_by, None,
            "claiming by id must not disturb the feature the selectors prefer"
        );
    }

    /// Criterion 3. A live claim held by somebody else is the one case where
    /// taking the feature has to fail, and it has to fail as a *refusal* —
    /// exit 6, nothing written — rather than by quietly overwriting the holder.
    #[test]
    fn cmd_claim_refuses_a_feature_another_session_still_holds() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        db.add_feature(f);

        let outcome = execute_command(
            &mut db,
            Commands::Claim {
                id: "a".to_string(),
            },
            Some("agent-2"),
            1_000 + 600,
        );
        assert_eq!(outcome.exit_code(), EXIT_REFUSED);
        assert!(!outcome.is_dirty(), "a refusal must write nothing");
        assert_eq!(
            db.features["a"].claimed_by.as_deref(),
            Some("agent-1"),
            "the holder was overwritten by the caller that should have been refused"
        );
        assert_eq!(db.features["a"].claimed_at, Some(1_000));
    }

    /// The same caller re-running `claim` is refreshing its own lease, not
    /// colliding with anyone — a worker that claims at the start of each turn
    /// must not start refusing itself halfway through a long feature.
    #[test]
    fn cmd_claim_refreshes_the_callers_own_lease() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        db.add_feature(f);

        let outcome = execute_command(
            &mut db,
            Commands::Claim {
                id: "a".to_string(),
            },
            Some("agent-1"),
            1_000 + 3_600,
        );
        assert!(outcome.succeeded());
        assert_eq!(db.features["a"].claimed_at, Some(1_000 + 3_600));
    }

    /// A claim on merged or wontfix work is exactly the state that made 22 of
    /// this plan's claims read live forever; the command that could put one
    /// back would reopen it.
    #[test]
    fn cmd_claim_refuses_finished_work() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.status = FeatureStatus::Merged;
        db.add_feature(f);

        let outcome = execute_command(
            &mut db,
            Commands::Claim {
                id: "a".to_string(),
            },
            Some("agent-1"),
            1_000,
        );
        assert_eq!(outcome.exit_code(), EXIT_REFUSED);
        assert_eq!(db.features["a"].claimed_by, None);
    }

    /// Criterion 1, and the half of it that is easy to get wrong: releasing is
    /// giving up the *claim*, not the work. A feature that reached `coded`
    /// still reads `coded` with nobody holding it — rewinding the status here
    /// would throw away the only record of how far the work actually got.
    #[test]
    fn cmd_release_claim_clears_both_fields_and_leaves_status_untouched() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.status = FeatureStatus::Coded;
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        db.add_feature(f);

        let outcome = execute_command(
            &mut db,
            Commands::ReleaseClaim {
                id: "a".to_string(),
                force: false,
            },
            Some("agent-1"),
            1_000 + 600,
        );
        assert!(outcome.is_dirty(), "the release has to reach the store");
        assert_eq!(db.features["a"].claimed_by, None);
        assert_eq!(db.features["a"].claimed_at, None);
        assert_eq!(
            db.features["a"].status,
            FeatureStatus::Coded,
            "releasing a claim must not rewind the work behind it"
        );
        assert!(
            claim_state(&db.features["a"], 1_000 + 600).is_reclaimable(),
            "the feature has to be free for the next caller"
        );
    }

    /// Test plan, line 2: releasing somebody else's live claim is refused, and
    /// refused with nothing written. Two sessions each releasing the other's
    /// claim is precisely the race the lease exists to prevent.
    #[test]
    fn cmd_release_claim_refuses_another_sessions_live_claim() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        db.add_feature(f);

        let outcome = execute_command(
            &mut db,
            Commands::ReleaseClaim {
                id: "a".to_string(),
                force: false,
            },
            Some("agent-2"),
            1_000 + 600,
        );
        assert_eq!(outcome.exit_code(), EXIT_REFUSED);
        assert!(!outcome.is_dirty());
        assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));
    }

    /// `--force` is the operator's way through, and it is the reason the
    /// refusal above can afford to be strict: clearing up after a session that
    /// died must not mean hand-editing the sidecar, which is what it meant
    /// before this command existed.
    #[test]
    fn cmd_release_claim_force_takes_a_live_claim_away() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        db.add_feature(f);

        let outcome = execute_command(
            &mut db,
            Commands::ReleaseClaim {
                id: "a".to_string(),
                force: true,
            },
            Some("operator"),
            1_000 + 600,
        );
        assert!(outcome.is_dirty());
        assert_eq!(db.features["a"].claimed_by, None);
    }

    /// An expired claim blocks nobody — `select-next` has always handed those
    /// out — so tidying one away is not a takeover and needs no `--force`.
    #[test]
    fn cmd_release_claim_needs_no_force_for_a_dead_claim() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        db.add_feature(f);

        let outcome = execute_command(
            &mut db,
            Commands::ReleaseClaim {
                id: "a".to_string(),
                force: false,
            },
            Some("agent-2"),
            1_000 + 6 * 3_600,
        );
        assert!(outcome.succeeded() && outcome.is_dirty());
        assert_eq!(db.features["a"].claimed_by, None);
    }

    /// Releasing what nobody holds is the state the caller asked for, so it
    /// exits 0 and writes nothing. A session-end hook that runs this after the
    /// lease has already lapsed must not fail for having been beaten to it.
    #[test]
    fn cmd_release_claim_on_an_unclaimed_feature_is_not_a_failure() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));

        let outcome = execute_command(
            &mut db,
            Commands::ReleaseClaim {
                id: "a".to_string(),
                force: false,
            },
            Some("agent-1"),
            1_000,
        );
        assert!(outcome.succeeded());
        assert!(!outcome.is_dirty(), "there was nothing to write");
    }

    /// Criterion 4, at the line the plan view prints. An ungrouped feature is
    /// rendered by the same function the group tree uses, so the claim cannot
    /// be present in one and missing from the other — which is exactly how it
    /// went missing in the first place.
    #[test]
    fn an_ungrouped_features_plan_line_carries_its_claim() {
        let mut db = Database::new();
        let mut f = make_feature("loose");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        db.add_feature(f);

        assert_eq!(
            ungrouped_features(&db),
            vec!["loose"],
            "a feature no group contains is what this section is for"
        );
        let line = plan_feature_line(&db, "loose", &db.features["loose"], true, 1_000 + 600);
        assert!(
            line.contains("claimed by agent-1"),
            "an ungrouped feature's holder is invisible in the plan view: {}",
            line
        );
    }

    /// The other half of the same criterion: a feature a group *does* contain
    /// is not listed loose as well, or the plan view would name it twice and
    /// the section would stop meaning "nobody planned this".
    #[test]
    fn ungrouped_features_excludes_what_a_group_contains() {
        let mut db = Database::new();
        db.add_feature(make_feature("inside"));
        db.add_feature(make_feature("loose"));
        let mut g = make_group("g1");
        g.children.push(GroupChild::Feature("inside".to_string()));
        db.add_group(g);

        assert_eq!(ungrouped_features(&db), vec!["loose"]);
    }

    /// Criterion 5. A worktree is the most expensive evidence there is that
    /// somebody means to work a feature; the listing that reports one has to
    /// say whether the ledger agrees. "Unclaimed" is spelled out rather than
    /// left blank, because a blank column reads as nothing to report.
    #[test]
    fn worktree_status_names_an_unclaimed_features_state_out_loud() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));

        let note = worktree_claim_note(&db, "a", 1_000);
        assert!(
            note.to_lowercase().contains("unclaimed"),
            "a worktree on unclaimed work says so: {}",
            note
        );

        db.get_feature_mut("a").unwrap().claimed_by = Some("agent-1".to_string());
        db.get_feature_mut("a").unwrap().claimed_at = Some(1_000);
        let note = worktree_claim_note(&db, "a", 1_000 + 600);
        assert!(
            note.contains("claimed by agent-1"),
            "a worktree on claimed work names the holder: {}",
            note
        );
        assert!(
            !note.to_lowercase().contains("unclaimed"),
            "the two states must not read alike: {}",
            note
        );
    }

    /// The same string, withheld from finished work. `claim` refuses a merged
    /// or wontfix feature with exit 6, so a row reading
    /// `UNCLAIMED — nobody holds it; forgectl claim <id>` would be advice this
    /// binary rejects — and a worktree left behind by a merge is the ordinary
    /// case, not a corner, which is why `cleanup-worktrees` exists.
    #[test]
    fn worktree_status_calls_a_finished_features_worktree_finished() {
        for status in [FeatureStatus::Merged, FeatureStatus::Wontfix] {
            let mut db = Database::new();
            let mut f = make_feature("a");
            f.status = status;
            db.add_feature(f);

            let note = worktree_claim_note(&db, "a", 1_000);
            assert!(
                !note.to_uppercase().contains("UNCLAIMED"),
                "{} work is not work nobody has taken: {}",
                status,
                note
            );
            assert!(
                !note.contains("forgectl claim"),
                "the row advises a command that refuses {}: {}",
                status,
                note
            );
            assert!(
                note.contains("cleanup-worktrees"),
                "nothing tells the operator what the leftover worktree is for: {}",
                note
            );
        }
    }

    /// A worktree on a branch no feature names has no claim state to report,
    /// and must not borrow one. `worktree-status` resolves the id by branch
    /// name and prints `?` when nothing matches.
    #[test]
    fn worktree_status_says_so_when_no_feature_owns_the_branch() {
        let db = Database::new();
        let note = worktree_claim_note(&db, "?", 1_000);
        assert!(note.contains("no feature"), "{}", note);
        assert!(!note.to_lowercase().contains("unclaimed"), "{}", note);
    }

    /// The refusal has to answer "how long is left", and the lease length
    /// lives in forge-core where the answer can be computed once.
    #[test]
    fn a_live_claim_reports_the_lease_it_has_left() {
        let held = ClaimState::Held {
            by: "agent-1".to_string(),
            secs_held: 3_600,
        };
        assert_eq!(held.secs_remaining(), Some(3 * 3_600));
        assert_eq!(
            ClaimState::Expired {
                by: "agent-1".to_string(),
                secs_ago: 60,
            }
            .secs_remaining(),
            None,
            "a claim nobody has to wait for has no time left to report"
        );
        assert_eq!(ClaimState::Unclaimed.secs_remaining(), None);
    }

    #[test]
    fn human_duration_picks_the_unit_that_says_something() {
        assert_eq!(human_duration(45), "45s");
        assert_eq!(human_duration(600), "10m");
        assert_eq!(human_duration(6 * 3600), "6.0h");
        assert_eq!(human_duration(3 * 86_400), "3.0d");
    }

    /// The line each surface prints has to make the three states tellable
    /// apart at a glance — that they were not is the whole defect.
    #[test]
    fn claim_line_distinguishes_held_from_expired_from_released() {
        let held = claim_line(&ClaimState::Held {
            by: "agent-1".to_string(),
            secs_held: 600,
        })
        .unwrap();
        assert!(held.contains("claimed by agent-1"), "{}", held);
        assert!(!held.contains("expired"), "{}", held);

        let expired = claim_line(&ClaimState::Expired {
            by: "worker-race".to_string(),
            secs_ago: 6 * 3600,
        })
        .unwrap();
        assert!(expired.contains("expired"), "{}", expired);
        assert!(expired.contains("worker-race"), "{}", expired);
        assert!(
            expired.contains("free to take"),
            "an expired claim must say it is available: {}",
            expired
        );

        let released = claim_line(&ClaimState::Released {
            by: "agent-1".to_string(),
        })
        .unwrap();
        assert!(released.contains("released"), "{}", released);

        assert!(claim_line(&ClaimState::Unclaimed).is_none());
    }

    #[test]
    fn claim_state_labels_are_stable_tokens_for_json_callers() {
        assert_eq!(claim_state_label(&ClaimState::Unclaimed), "unclaimed");
        assert_eq!(
            claim_state_label(&ClaimState::Held {
                by: "a".to_string(),
                secs_held: 0
            }),
            "held"
        );
        assert_eq!(
            claim_state_label(&ClaimState::Expired {
                by: "a".to_string(),
                secs_ago: 0
            }),
            "expired"
        );
        assert_eq!(
            claim_state_label(&ClaimState::Released {
                by: "a".to_string()
            }),
            "released"
        );
    }

    #[test]
    fn cmd_select_next_without_claim_never_mutates() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let dirty = in_clean_trunk("forgectl-lib-select-next-pure-read-test", || {
            execute_command(
                &mut db,
                Commands::SelectNext {
                    allow_dirty: false,
                    claim: false,
                },
                Some("agent-1"),
                1_000,
            )
            .is_dirty()
        });
        assert!(!dirty, "a plain select must stay a pure read");
        assert!(db.features["a"].claimed_by.is_none());
        assert_eq!(db.features["a"].status, FeatureStatus::Proposed);
    }

    /// `--claim` on select-batch only claims the primary pick — claiming
    /// every speculative candidate too would lock out the parallelism
    /// speculative selection exists for.
    #[test]
    fn cmd_select_batch_claim_claims_only_the_primary() {
        let mut db = Database::new();
        db.add_group_simple("p1", "P1");
        // Both declare files, and different ones: `select_batch` refuses a
        // speculative slot to a candidate with no `expected_touchpoints`, so
        // without these the assertion below would hold on a `b` that was
        // never offered.
        let mut a = make_feature("a");
        a.expected_touchpoints = vec!["src/a.rs".into()];
        let mut b = make_feature("b");
        b.parallel_safe = true;
        b.expected_touchpoints = vec!["src/b.rs".into()];
        db.add_feature(a);
        db.add_feature(b);
        db.assign_feature("a", "p1").unwrap();
        assert!(
            db.select_batch(Some("agent-1"), 1_000, 2)
                .contains(&"b".to_string()),
            "b has to actually be a speculative pick for the claim assertion to mean anything"
        );
        let dirty = in_clean_trunk("forgectl-lib-select-batch-claim-test", || {
            execute_command(
                &mut db,
                Commands::SelectBatch {
                    max_speculative: 2,
                    allow_dirty: false,
                    claim: true,
                    explain: false,
                },
                Some("agent-1"),
                1_000,
            )
            .is_dirty()
        });
        assert!(dirty);
        assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));
        assert!(
            db.features["b"].claimed_by.is_none(),
            "speculative picks must stay unclaimed so another caller can take them"
        );
    }

    /// End-to-end: `--claim` actually reaches the parsed command and the
    /// handler that acts on it, not just the handler in isolation.
    #[test]
    fn select_next_claim_flag_end_to_end() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let cli = Cli::try_parse_from(["forgectl", "select-next", "--claim"]).expect("parse");
        match &cli.command {
            Commands::SelectNext { claim, .. } => assert!(*claim),
            other => panic!("wrong command: {}", command_name(other)),
        }
        // `select-next` with no `--allow-dirty` parses to `allow_dirty: false`,
        // so this reaches the same working-tree probe the handler tests do.
        let dirty = in_clean_trunk("forgectl-lib-select-next-e2e-test", || {
            execute_command(&mut db, cli.command, Some("agent-1"), 1_000).is_dirty()
        });
        assert!(dirty);
        assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));
        assert_eq!(db.features["a"].status, FeatureStatus::InProgress);
    }

    /// `tick` used to pass the raw, unnormalized `agent` straight to
    /// `select_batch`, while `select-next`/`select-batch`/`show-ready` all
    /// normalized an unset `$FORGECTL_AGENT` to a shared literal first. A
    /// feature `select-next --claim`ed by that normalized caller would read
    /// inside `tick` as blocked by someone else, even though it is the
    /// identical caller resuming its own claim. `caller_of` is the one
    /// normalizer now, and this holds it: `tick` and the selectors have to
    /// resolve an absent identity to the same string. `db.record_select` is
    /// the observable proxy — it only fires for features `tick` actually
    /// judged selectable.
    #[test]
    fn tick_agrees_with_select_next_about_an_anonymous_caller() {
        // `tick` syncs against whatever git repository the process is standing
        // in, and the tests that chdir into a fixture repo move it out from
        // under this one. When that race was lost, sync found the fixture's
        // `merge: a` commit, marked feature `a` merged, and left nothing
        // selectable — a failure that looked like the claim bug this test
        // guards rather than the borrowed working directory it actually was.
        let _guard = lock_cwd();
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.claimed_by = Some(caller_of(None).to_string());
        f.claimed_at = Some(1_000);
        // Ungrouped, non-parallel-safe features are only ever selected via
        // `bumped_now` — irrelevant to what's under test, just what makes
        // this feature reach the claim check at all without a group fixture.
        f.bumped_now = true;
        db.add_feature(f);

        let _ = execute_command(&mut db, Commands::Tick { allow_dirty: true }, None, 1_000);

        assert!(
            db.select_history.iter().any(|r| r.feature_id == "a"),
            "tick must resolve an absent identity the same way the selectors do"
        );
    }

    /// The third line of the test plan, and criterion 2's teeth: a claim
    /// records the **full** agent id, and a second caller that named itself
    /// nothing cannot inherit it while the lease is live.
    ///
    /// The two ids are built the way the binary builds them — a node
    /// fingerprint from `agent_id`, and a name half from
    /// `fresh_generated_name`, which is what a second *process* would get.
    /// That is deliberate: hand-writing two obviously different names would
    /// test `is_claim_blocking`, which was never broken. What was broken is
    /// that both of these used to be the same string.
    ///
    /// Two-phase, so a pass cannot come from nothing having been selectable.
    /// Phase 1 refuses the second caller — with one shared literal that claim
    /// looked like the first caller reclaiming its own feature, so `claim`
    /// reported nothing displaced and two sessions worked one feature. Phase 2
    /// lets the holder through.
    #[test]
    fn two_anonymous_callers_on_one_node_do_not_inherit_each_others_claim() {
        let node = "b8b7cb0f2f8a4a1e9c5d3f7a1b2c3d4e5f60718293a4b5c6d7e8f9a0b1c2d3e4";
        let w1 =
            forge_core::node::agent_id(Some(node), Some(&forge_core::node::fresh_generated_name()));
        let w2 =
            forge_core::node::agent_id(Some(node), Some(&forge_core::node::fresh_generated_name()));

        let mut db = Database::new();
        let mut f = make_feature("a");
        f.bumped_now = true;
        db.add_feature(f);

        let cli = Cli::try_parse_from(["forgectl", "claim", "a"]).expect("parse");
        let taken = execute_command(&mut db, cli.command, Some(w1.as_str()), 1_000);
        assert!(
            taken.is_dirty(),
            "the first caller must be able to take a free feature"
        );
        assert_eq!(db.features["a"].claimed_by.as_deref(), Some(w1.as_str()));
        // The recorded holder is the whole agent id, node half included — a
        // claim that recorded only the name half would namespace nothing.
        let recorded = db.features["a"].claimed_by.clone().unwrap();
        let (recorded_node, recorded_name) = recorded
            .split_once(forge_core::node::AGENT_ID_SEPARATOR)
            .expect("a claim has to record <node-id>/<agent-name>");
        assert_eq!(
            recorded_node, node,
            "a claim has to record this node's id: {recorded}"
        );
        assert!(
            recorded_name.starts_with(forge_core::node::GENERATED_NAME_PREFIX),
            "and the name half has to be the one the caller was minted with: {recorded}"
        );

        // Phase 1: blocked. The lease is live and the holder is a different
        // agent id, so the selectors must not offer it and `claim` must refuse.
        assert_eq!(db.select_next(Some(w2.as_str()), 1_100), None);
        assert!(db.ready_features_for(Some(w2.as_str()), 1_100).is_empty());
        let refused = execute_command(
            &mut db,
            Commands::Claim { id: "a".into() },
            Some(w2.as_str()),
            1_100,
        );
        assert!(
            !refused.is_dirty(),
            "a second agent id must not silently inherit a live claim"
        );
        assert_eq!(
            db.features["a"].claimed_by.as_deref(),
            Some(w1.as_str()),
            "the claim must still name the agent that took it"
        );

        // Phase 2: allowed. The same full agent id resumes its own work, so a
        // pass above cannot have come from the feature being unselectable.
        assert_eq!(
            db.select_next(Some(w1.as_str()), 1_100).as_deref(),
            Some("a")
        );
        let resumed = execute_command(
            &mut db,
            Commands::Claim { id: "a".into() },
            Some(w1.as_str()),
            1_100,
        );
        assert!(
            resumed.is_dirty(),
            "the holder must be able to refresh its own lease"
        );
    }

    /// Criterion 2 at the CLI's own boundary: two callers on one node that
    /// name no agent do not become one caller.
    #[test]
    fn two_unnamed_callers_are_two_callers() {
        let one = forge_core::node::fresh_generated_name();
        let two = forge_core::node::fresh_generated_name();
        assert_ne!(one, two);
        // And what `caller_of` hands an anonymous command is one of those, not
        // a literal every anonymous command shares.
        let anonymous = caller_of(None);
        assert!(
            anonymous.starts_with(forge_core::node::GENERATED_NAME_PREFIX),
            "{anonymous}"
        );
        assert_ne!(anonymous, "unidentified");
    }

    #[test]
    fn cmd_adhoc_start_and_integrate() {
        let mut db = Database::new();
        let result = db.adhoc_start("adhoc1", "feature/adhoc-test");
        assert!(result.is_ok());
        assert!(db.features["adhoc1"].adhoc);
        assert_eq!(db.features["adhoc1"].branch_name, "feature/adhoc-test");
        db.add_group_simple("phase1", "P1");
        let result = db.adhoc_integrate("adhoc1", "phase1");
        assert!(result.is_ok());
        assert!(!db.features["adhoc1"].adhoc);
        assert!(db.groups["phase1"]
            .children
            .contains(&GroupChild::Feature("adhoc1".to_string())));
    }

    #[test]
    fn cmd_adhoc_integrate_rejects_non_adhoc() {
        let mut db = Database::new();
        let f = make_feature("feat1");
        db.add_feature(f);
        db.add_group_simple("phase1", "P1");
        let result = db.adhoc_integrate("feat1", "phase1");
        assert!(result.is_err());
    }

    #[test]
    fn cmd_adhoc_start_rejects_duplicate() {
        let mut db = Database::new();
        db.adhoc_start("feat1", "feature/test").unwrap();
        let result = db.adhoc_start("feat1", "feature/test");
        assert!(result.is_err());
    }

    // --- Capabilities ---

    #[test]
    fn caps_unset_grants_spec_and_plan_but_not_replan() {
        let caps = parse_caps(None).unwrap();
        assert!(caps.contains(&Capability::Spec));
        assert!(caps.contains(&Capability::Plan));
        assert!(!caps.contains(&Capability::Replan));
    }

    #[test]
    fn caps_set_but_empty_grants_nothing() {
        // Distinct from unset: an explicit empty value is the read-only posture,
        // not "I forgot to configure this".
        assert_eq!(parse_caps(Some("")).unwrap(), Vec::new());
    }

    #[test]
    fn caps_all_grants_everything() {
        assert_eq!(parse_caps(Some("all")).unwrap(), ALL_CAPS.to_vec());
        // `all` wins wherever it appears in the list.
        assert_eq!(parse_caps(Some("spec,all")).unwrap(), ALL_CAPS.to_vec());
    }

    #[test]
    fn caps_parse_accepts_commas_spaces_and_case() {
        let caps = parse_caps(Some("Spec, REPLAN plan")).unwrap();
        assert_eq!(
            caps,
            vec![Capability::Spec, Capability::Plan, Capability::Replan]
        );
    }

    #[test]
    fn caps_parse_rejects_unknown_token() {
        let err = parse_caps(Some("spec,re-plan")).unwrap_err();
        assert!(err.contains("re-plan"), "{}", err);
        // A typo must not silently degrade to a partial grant.
        assert!(parse_caps(Some("replan,bogus")).is_err());
    }

    #[test]
    fn caps_replan_commands_are_gated() {
        let default = parse_caps(None).unwrap();
        let replan_cmds = vec![
            Commands::AddDependency {
                feature: "a".into(),
                depends_on: "b".into(),
            },
            Commands::RemoveDependency {
                feature: "a".into(),
                depends_on: "b".into(),
            },
            Commands::SetParallelSafe {
                id: "a".into(),
                safe: true,
            },
            Commands::SetParallelGroup {
                id: "a".into(),
                group: None,
            },
            Commands::GroupRemoveFeature {
                group_id: "g".into(),
                feature_id: "a".into(),
            },
            Commands::GroupRemoveChild {
                parent_id: "g".into(),
                child_id: "h".into(),
            },
            Commands::SetGroupDepends {
                group_id: "g".into(),
                depends_on: "h".into(),
            },
            Commands::RemoveGroupDepends {
                group_id: "g".into(),
                depends_on: "h".into(),
            },
            Commands::SetGroupParallel {
                group_id: "g".into(),
                parallel: true,
            },
            Commands::SetGroupScoutFeature {
                group_id: "g".into(),
                feature_id: None,
            },
            Commands::AddParallelGroup {
                group_id: "g".into(),
                group_name: "p".into(),
                feature_ids: vec![],
            },
            Commands::RemoveParallelGroup {
                group_id: "g".into(),
                group_name: "p".into(),
            },
            Commands::Bump { id: "a".into() },
            Commands::BumpNow { id: "a".into() },
            Commands::ClearBumpNow { id: "a".into() },
            Commands::AdhocIntegrate {
                id: "a".into(),
                group: "g".into(),
            },
        ];
        for cmd in &replan_cmds {
            assert_eq!(
                required_capability(cmd),
                Some(Capability::Replan),
                "{:?} should require replan",
                cmd
            );
            assert!(
                check_capability(cmd, &default, None).is_err(),
                "{:?} should be refused by default",
                cmd
            );
            assert!(
                check_capability(cmd, ALL_CAPS, None).is_ok(),
                "{:?} should pass with all caps",
                cmd
            );
        }
    }

    /// `gate-sha-binding`: declaring a verdict, merging on it, moving what the
    /// verdict is even about, and replacing the whole plan wholesale all need
    /// the `gate` capability now — none of the four is in the default grant.
    ///
    /// Two-phase, like every capability test in this module: the same command
    /// is checked blocked under the default grant and permitted once `gate`
    /// is held, rather than trusting `required_capability` alone. Before this
    /// feature these four were `required_capability(cmd) == None` and
    /// `check_capability(cmd, &[], None).is_ok()` — see the defeat run in this
    /// feature's notes for the exact diff that makes this test fail again.
    #[test]
    fn caps_gate_commands_are_gated() {
        let default = parse_caps(None).unwrap();
        let gate_cmds = vec![
            Commands::SetCi {
                id: "a".into(),
                green: Some(true),
                collected: None,
                executed: None,
            },
            Commands::SetReview {
                id: "a".into(),
                verdict: GateVerdict::Pass,
            },
            Commands::MergeFeature {
                id: "a".into(),
                no_push: false,
            },
            Commands::SetDefaultBranch {
                branch: "trunkish".into(),
            },
            Commands::Import {
                path: Some(PathBuf::from("backup.json")),
                force: true,
            },
        ];
        for cmd in &gate_cmds {
            assert_eq!(
                required_capability(cmd),
                Some(Capability::Gate),
                "{:?} should require gate",
                cmd
            );
            assert!(
                check_capability(cmd, &default, None).is_err(),
                "{:?} should be refused by default",
                cmd
            );
            assert!(
                check_capability(cmd, &[Capability::Gate], None).is_ok(),
                "{:?} should pass holding gate alone",
                cmd
            );
            assert!(
                check_capability(cmd, ALL_CAPS, None).is_ok(),
                "{:?} should pass with all caps",
                cmd
            );
            // Holding every OTHER family is not holding this one.
            for other in [Capability::Spec, Capability::Plan, Capability::Replan] {
                assert!(
                    check_capability(cmd, &[other], None).is_err(),
                    "{:?} should still be refused holding only {}",
                    cmd,
                    other.as_str()
                );
            }
        }
    }

    /// **Criterion 3's repro, made permanent.** `FORGECTL_CAPS=''` (the
    /// read-only posture: the variable is set but empty, so `parse_caps`
    /// grants nothing) used to let `import --force` replace the whole store
    /// while `bump-now` in the same posture was correctly refused — the
    /// asymmetry the spec calls out by name. Both must now refuse the same
    /// way.
    #[test]
    fn caps_import_force_matches_bump_now_in_the_read_only_posture() {
        let read_only: Vec<Capability> = Vec::new();
        let import = Commands::Import {
            path: Some(PathBuf::from("backup.json")),
            force: true,
        };
        let bump_now = Commands::BumpNow { id: "a".into() };
        assert!(
            check_capability(&import, &read_only, None).is_err(),
            "import --force must be refused under FORGECTL_CAPS=''"
        );
        assert!(
            check_capability(&bump_now, &read_only, None).is_err(),
            "bump-now must be refused under FORGECTL_CAPS=''"
        );
    }

    #[test]
    fn caps_plan_and_spec_commands_pass_by_default() {
        let default = parse_caps(None).unwrap();
        let cmds = vec![
            Commands::AddGroup {
                id: "g".into(),
                name: "G".into(),
                goal: "goal".into(),
                completion: "all".into(),
                n_of_m: None,
            },
            Commands::GroupAddFeature {
                group_id: "g".into(),
                feature_id: "a".into(),
            },
            Commands::GroupAddChild {
                parent_id: "g".into(),
                child_id: "h".into(),
            },
            Commands::AdhocStart {
                id: "a".into(),
                branch: "feature/a".into(),
            },
            Commands::SetCriteria {
                id: "a".into(),
                criteria: vec!["c".into()],
            },
            Commands::SetTestPlan {
                id: "a".into(),
                steps: vec!["t".into()],
            },
            Commands::SetRisk {
                id: "a".into(),
                risk: 3,
            },
            Commands::SetHandoff {
                id: "a".into(),
                handoff: "h".into(),
            },
            Commands::SetProblem {
                id: "a".into(),
                problem: "p".into(),
            },
        ];
        for cmd in &cmds {
            let required =
                required_capability(cmd).expect("every command listed here is a gated one");
            assert!(
                check_capability(cmd, &default, None).is_ok(),
                "{:?} refused",
                cmd
            );
            assert!(
                check_capability(cmd, &[], None).is_err(),
                "{:?} should be refused in the read-only posture",
                cmd
            );
            // Holding *a* capability is not holding *this* one: a caller who
            // was granted `plan` must still be refused a spec edit, and the
            // refusal has to name both the command and the capability it
            // wants or there is nothing for the operator to act on. Checked
            // for every gated command, since none of this is a property of
            // whichever command was added most recently.
            for other in ALL_CAPS.iter().filter(|c| **c != required) {
                let refused = match check_capability(cmd, std::slice::from_ref(other), None) {
                    Err(why) => why,
                    Ok(()) => panic!("{:?} passed while holding only {}", cmd, other.as_str()),
                };
                assert!(
                    refused.contains(&command_name(cmd)),
                    "the refusal does not name the command: {}",
                    refused
                );
                assert!(
                    refused.contains(required.as_str()),
                    "the refusal does not name the capability: {}",
                    refused
                );
            }
        }
    }

    /// A log root a test built, with two runs in it, so the `forgectl ci` arms are
    /// exercised against something real rather than against an empty
    /// directory.
    fn ci_log_fixture(name: &str) -> (PathBuf, PathBuf) {
        let state =
            std::env::temp_dir().join(format!("forgectl-ci-cmd-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let root = state.join("logs").join("ci");
        // 2026-08-23T14:15:30Z and the day before it.
        for (at, line) in [
            (1_787_408_130u64, "thread 'x' panicked at plan/mod.rs:412"),
            (1_787_494_530, "all good here"),
        ] {
            let log = forge_ci::log::RunLog::open(&root, "flaky", at).unwrap();
            log.output("stdout", at, line).unwrap();
        }
        (state, root)
    }

    /// Criterion 5 names the command, not just the library underneath it: a
    /// search reports the run id, the date and the matching line. Formatting
    /// is a pure function precisely so this can be asserted.
    #[test]
    fn ci_grep_reports_the_date_run_and_line_of_every_hit() {
        let (state, root) = ci_log_fixture("grep");
        let report = forge_ci::log::grep(&root, "panicked").unwrap();
        let lines = grep_lines(&root, "panicked", &report);

        assert_eq!(
            lines[0],
            format!(
                "2026-08-22  20260822T141530Z-flaky  stdout  {}",
                "thread 'x' panicked at plan/mod.rs:412"
            )
        );
        assert_eq!(lines[1], format!("1 line(s) in {}", root.display()));
        assert_eq!(lines.len(), 2);

        // The same content as JSON, which is what a caller consumes.
        let json = grep_json(&root, "panicked", &report);
        assert_eq!(json["root"], root.display().to_string());
        assert_eq!(json["pattern"], "panicked");
        assert_eq!(json["unsearched"], serde_json::json!([]));
        let hit = &json["matches"][0];
        assert_eq!(hit["date"], "2026-08-22");
        assert_eq!(hit["run_id"], "20260822T141530Z-flaky");
        assert_eq!(hit["kind"], "stdout");
        assert_eq!(hit["line"], "thread 'x' panicked at plan/mod.rs:412");
        assert!(hit["file"]
            .as_str()
            .unwrap()
            .ends_with("2026/08/22/20260822T141530Z-flaky.jsonl"));

        let _ = std::fs::remove_dir_all(&state);
    }

    /// A search that found nothing says so, and a search that could not open a
    /// partition says *that* rather than reporting an absence — an unsearched
    /// archive is not evidence the flake never happened.
    #[test]
    fn ci_grep_separates_finding_nothing_from_failing_to_look() {
        let (state, root) = ci_log_fixture("grep-empty");
        let empty = forge_ci::log::grep(&root, "no such thing").unwrap();
        assert_eq!(
            grep_lines(&root, "no such thing", &empty),
            vec![format!(
                "No CI log under {} holds 'no such thing'.",
                root.display()
            )]
        );

        let broken = forge_ci::log::GrepReport {
            matches: empty.matches.clone(),
            unreadable: vec!["cannot read /x.jsonl.gz: gzip -dc failed".to_string()],
        };
        let lines = grep_lines(&root, "no such thing", &broken);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("unsearched: cannot read /x.jsonl.gz")),
            "{:?}",
            lines
        );
        assert_eq!(
            grep_json(&root, "no such thing", &broken)["unsearched"],
            serde_json::json!(["cannot read /x.jsonl.gz: gzip -dc failed"])
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn caps_queries_and_reality_recording_are_ungated() {
        // Read-only queries and "what git/CI actually did" are never gated:
        // they describe reality rather than reshaping the plan.
        let ungated = vec![
            Commands::ShowReady,
            Commands::StatusSummary,
            Commands::ShowFeature { id: "a".into() },
            Commands::SelectNext {
                allow_dirty: false,
                claim: false,
            },
            Commands::CheckClean,
            Commands::SyncAll { id: "a".into() },
            Commands::SetBranch {
                id: "a".into(),
                sha: "abc".into(),
            },
            Commands::CheckMergeReady { id: "a".into() },
            Commands::IdleWork,
            // Reading this node's own CI logs, and applying the operator's own
            // retention policy to them, are both facts about this machine's
            // disk rather than edits to the plan.
            Commands::Ci {
                command: CiCommands::Grep {
                    pattern: "panicked".into(),
                    json: false,
                },
            },
            Commands::Ci {
                command: CiCommands::Prune { dry_run: true },
            },
        ];
        for cmd in &ungated {
            assert_eq!(
                required_capability(cmd),
                None,
                "{:?} should be ungated",
                cmd
            );
            assert!(
                check_capability(cmd, &[], None).is_ok(),
                "{:?} refused",
                cmd
            );
        }
    }

    #[test]
    fn caps_refusal_message_names_command_agent_and_fix() {
        let cmd = Commands::AddDependency {
            feature: "f12".into(),
            depends_on: "f7".into(),
        };
        let msg =
            check_capability(&cmd, &parse_caps(None).unwrap(), Some("implementer")).unwrap_err();
        assert!(msg.contains("'add-dependency'"), "{}", msg);
        assert!(msg.contains("'replan'"), "{}", msg);
        assert!(msg.contains("implementer"), "{}", msg);
        assert!(msg.contains("granted: spec, plan"), "{}", msg);
        // The suggested grant preserves what the caller already holds.
        assert!(msg.contains("FORGECTL_CAPS=spec,plan,replan"), "{}", msg);
    }

    /// The refusal has to name whoever was refused, and it must not attribute
    /// the name to a layer it cannot see: an agent id's name half comes from
    /// `$FORGECTL_AGENT`, from a global `agent_name:`, or from this process's
    /// nonce, and `check_capability` is handed only the resolved string.
    #[test]
    fn caps_refusal_message_names_the_caller_without_naming_a_layer() {
        let cmd = Commands::BumpNow { id: "a".into() };
        let msg = check_capability(&cmd, &[], None).unwrap_err();
        assert!(msg.contains("supplied no identity"), "{}", msg);
        assert!(msg.contains("granted: none"), "{}", msg);

        let node = "b8b7cb0f2f8a4a1e9c5d3f7a1b2c3d4e5f60718293a4b5c6d7e8f9a0b1c2d3e4";
        let named = check_capability(&cmd, &[], Some(&format!("{node}/worker-1"))).unwrap_err();
        assert!(
            named.contains(&format!("agent '{node}/worker-1'")),
            "{}",
            named
        );
        assert!(
            !named.contains("$FORGECTL_AGENT"),
            "the refusal must not claim a layer it cannot see: {}",
            named
        );
    }

    /// One exemplar of every command the gate assigns a capability to.
    ///
    /// Built out in full, rather than sampled, so the footer sweep below can
    /// assert it has accounted for every name the footer prints: a command
    /// that joins a family and is not added here fails that count instead of
    /// silently dropping out of the coverage.
    fn every_gated_command() -> Vec<Commands> {
        vec![
            // replan
            Commands::AddDependency {
                feature: "a".into(),
                depends_on: "b".into(),
            },
            Commands::RemoveDependency {
                feature: "a".into(),
                depends_on: "b".into(),
            },
            Commands::SetParallelSafe {
                id: "a".into(),
                safe: true,
            },
            Commands::SetParallelGroup {
                id: "a".into(),
                group: None,
            },
            Commands::GroupRemoveFeature {
                group_id: "g".into(),
                feature_id: "a".into(),
            },
            Commands::GroupRemoveChild {
                parent_id: "g".into(),
                child_id: "h".into(),
            },
            Commands::SetGroupDepends {
                group_id: "g".into(),
                depends_on: "h".into(),
            },
            Commands::RemoveGroupDepends {
                group_id: "g".into(),
                depends_on: "h".into(),
            },
            Commands::SetGroupParallel {
                group_id: "g".into(),
                parallel: true,
            },
            Commands::SetGroupScoutFeature {
                group_id: "g".into(),
                feature_id: None,
            },
            Commands::AddParallelGroup {
                group_id: "g".into(),
                group_name: "p".into(),
                feature_ids: vec![],
            },
            Commands::RemoveParallelGroup {
                group_id: "g".into(),
                group_name: "p".into(),
            },
            Commands::Bump { id: "a".into() },
            Commands::BumpNow { id: "a".into() },
            Commands::ClearBumpNow { id: "a".into() },
            Commands::Reopen { id: "a".into() },
            Commands::AdhocIntegrate {
                id: "a".into(),
                group: "g".into(),
            },
            Commands::RemoveFeature { id: "a".into() },
            // plan
            Commands::AddFeature {
                id: "a".into(),
                problem: "p".into(),
                branch_name: "feature/a".into(),
                status: FeatureStatus::Proposed,
                acceptance_criteria: vec![],
                test_plan: vec![],
                agent_handoff: String::new(),
                kind: FeatureKind::Feature,
                risk: 5,
                touchpoints: vec![],
                test_surfaces: vec![],
            },
            Commands::AddGroup {
                id: "g".into(),
                name: "G".into(),
                goal: "goal".into(),
                completion: "all".into(),
                n_of_m: None,
            },
            Commands::GroupAddFeature {
                group_id: "g".into(),
                feature_id: "a".into(),
            },
            Commands::GroupAddChild {
                parent_id: "g".into(),
                child_id: "h".into(),
            },
            Commands::AdhocStart {
                id: "a".into(),
                branch: "feature/a".into(),
            },
            Commands::Capture {
                id: "a".into(),
                message: None,
                push: false,
                dry_run: true,
                pathspecs: vec![],
            },
            Commands::SetGroupSerializationReason {
                group_id: "g".into(),
                reason: Some("why".into()),
            },
            // spec
            Commands::SetCriteria {
                id: "a".into(),
                criteria: vec!["c".into()],
            },
            Commands::SetTestPlan {
                id: "a".into(),
                steps: vec!["t".into()],
            },
            Commands::SetHandoff {
                id: "a".into(),
                handoff: "h".into(),
            },
            Commands::SetProblem {
                id: "a".into(),
                problem: "p".into(),
            },
            Commands::SetKind {
                id: "a".into(),
                kind: FeatureKind::Feature,
            },
            Commands::SetRisk {
                id: "a".into(),
                risk: 3,
            },
            Commands::SetSpecQuality {
                id: "a".into(),
                quality: Some("full".into()),
            },
            Commands::SetTouchpoints {
                id: "a".into(),
                touchpoints: vec!["src/lib.rs".into()],
            },
            Commands::SetTestSurfaces {
                id: "a".into(),
                surfaces: vec!["unit".into()],
            },
            // gate
            Commands::SetCi {
                id: "a".into(),
                green: Some(true),
                collected: None,
                executed: None,
            },
            Commands::SetReview {
                id: "a".into(),
                verdict: GateVerdict::Pass,
            },
            Commands::MergeFeature {
                id: "a".into(),
                no_push: false,
            },
            Commands::SetDefaultBranch {
                branch: "trunkish".into(),
            },
            Commands::Import {
                path: Some(PathBuf::from("backup.json")),
                force: true,
            },
        ]
    }

    /// Read `show-plan`'s capability block back the way an agent reads it:
    /// which family each command name is printed under.
    ///
    /// A two-space-indented line opens a family, a four-space-indented line
    /// lists commands in the open one, and the closing prose — two-space
    /// indented, opening no family — closes it again.
    ///
    /// Rendered under the default grant, because which family a command is
    /// filed under does not depend on what the caller holds; the tests that
    /// care about the grant render the block themselves.
    fn footer_families() -> std::collections::BTreeMap<String, Capability> {
        let mut out = std::collections::BTreeMap::new();
        let mut family: Option<Capability> = None;
        for line in capability_footer_lines(&parse_caps(None).unwrap(), None) {
            match line.strip_prefix("  ") {
                Some(rest) if !rest.starts_with("  ") => {
                    family = Capability::parse(rest.split(' ').next().unwrap_or(""));
                }
                _ => {
                    let Some(cap) = family else { continue };
                    for name in line.split(',') {
                        let name = name.trim();
                        if !name.is_empty() {
                            out.insert(name.to_string(), cap);
                        }
                    }
                }
            }
        }
        out
    }

    /// The footer files every command under the capability the gate actually
    /// demands for it.
    ///
    /// This is the assertion the old footer could not have passed. It was two
    /// hand-written lines saying reshaping the DAG "(dependencies, groups,
    /// bump)" needed `replan`, while `group-add-feature` was gated on `plan` —
    /// and `show-plan` is the first thing every agent is told to run, so the
    /// contradiction was being read far more often than the gate was being
    /// hit. Reading the rendered text back and comparing it against
    /// `required_capability` is what makes a command changing family without
    /// the footer changing with it a test failure.
    #[test]
    fn the_plan_footer_files_each_command_under_the_family_the_gate_enforces() {
        let printed = footer_families();
        for cmd in every_gated_command() {
            let name = command_name(&cmd);
            let filed = printed
                .get(&name)
                .unwrap_or_else(|| panic!("show-plan's footer never names {}", name));
            assert_eq!(
                Some(*filed),
                required_capability(&cmd),
                "the footer files {} under {} while the gate requires {:?}",
                name,
                filed.as_str(),
                required_capability(&cmd).map(Capability::as_str),
            );
        }
        assert_eq!(
            printed.len(),
            every_gated_command().len(),
            "the footer prints {} commands and this sweep knows {}: {:?}",
            printed.len(),
            every_gated_command().len(),
            printed.keys().collect::<Vec<_>>(),
        );
    }

    /// The reported case, on all three surfaces at once.
    ///
    /// `forgectl group-add-feature e1-foundations <id>` succeeds with no
    /// `FORGECTL_CAPS` set and `bump-now` in the same posture is refused. The
    /// footer used to say the opposite about the first of those, so it is
    /// asserted here against the same default grant the gate is asked about,
    /// and against the list `show-capabilities` prints.
    #[test]
    fn grouping_is_granted_by_default_and_bump_now_is_not_on_every_surface() {
        let default = parse_caps(None).unwrap();
        let group = Commands::GroupAddFeature {
            group_id: "e1-foundations".into(),
            feature_id: "capability-footer-contradicts-itself".into(),
        };
        let bump = Commands::BumpNow {
            id: "capability-footer-contradicts-itself".into(),
        };

        // The gate.
        assert!(
            check_capability(&group, &default, None).is_ok(),
            "group-add-feature is refused under the default grant"
        );
        let refused = check_capability(&bump, &default, None)
            .expect_err("bump-now must be refused under the default grant");
        assert!(refused.contains("'replan'"), "{}", refused);

        // What `show-capabilities` prints.
        assert!(Capability::Plan
            .commands()
            .iter()
            .any(|c| c == "group-add-feature"));
        assert!(Capability::Replan
            .commands()
            .iter()
            .any(|c| c == "bump-now"));

        // What `show-plan`'s footer prints, including which side of the
        // grant it puts each family on for a caller holding the default.
        let printed = footer_families();
        assert_eq!(printed.get("group-add-feature"), Some(&Capability::Plan));
        assert_eq!(printed.get("bump-now"), Some(&Capability::Replan));
        let lines = capability_footer_lines(&default, None);
        assert!(
            footer_heading(&lines, Capability::Plan).contains("[yes]"),
            "{}",
            footer_heading(&lines, Capability::Plan)
        );
        assert!(
            footer_heading(&lines, Capability::Replan).contains("[NO ]"),
            "{}",
            footer_heading(&lines, Capability::Replan)
        );
    }

    /// The footer heading line that opens `cap`'s family.
    fn footer_heading(lines: &[String], cap: Capability) -> String {
        lines
            .iter()
            .find(|l| l.starts_with(&format!("  {} ", cap.as_str())))
            .unwrap_or_else(|| panic!("the footer has no {} heading", cap.as_str()))
            .clone()
    }

    /// The footer marks each family by what *this caller* holds, not by what
    /// the default grant holds.
    ///
    /// This is the assertion the first version of the block failed. It read
    /// `DEFAULT_CAPS` and printed "granted by default", so a caller running
    /// `FORGECTL_CAPS=spec` was told `plan` was granted while the gate was
    /// refusing every `plan` command it typed — and the closing advice told it
    /// to write up "the commands you are not granted" without the block ever
    /// marking which those were.
    #[test]
    fn the_footer_marks_families_by_the_callers_grant_not_by_the_default() {
        // `plan` is in the default grant, so a block computed from the default
        // cannot distinguish itself from one computed from this caller.
        assert!(DEFAULT_CAPS.contains(&Capability::Plan));

        let spec_only = capability_footer_lines(&[Capability::Spec], Some("spec"));
        assert!(
            footer_heading(&spec_only, Capability::Spec).contains("[yes]"),
            "{}",
            footer_heading(&spec_only, Capability::Spec)
        );
        assert!(
            footer_heading(&spec_only, Capability::Plan).contains("[NO ]"),
            "under FORGECTL_CAPS=spec the footer still calls plan granted: {}",
            footer_heading(&spec_only, Capability::Plan)
        );
        assert!(
            spec_only[0].contains("FORGECTL_CAPS: spec"),
            "the footer does not say how the grant was read: {}",
            spec_only[0]
        );
        assert!(
            spec_only.iter().any(|l| l.contains("self-granting")),
            "a caller missing a family is not told what to do about it"
        );

        let all = capability_footer_lines(ALL_CAPS, Some("all"));
        for cap in ALL_CAPS {
            assert!(
                footer_heading(&all, *cap).contains("[yes]"),
                "{}",
                footer_heading(&all, *cap)
            );
        }
        assert!(
            !all.iter().any(|l| l.contains("self-granting")),
            "a caller holding everything is warned about refusals it cannot hit"
        );

        let empty = capability_footer_lines(&[], Some(""));
        for cap in ALL_CAPS {
            assert!(
                footer_heading(&empty, *cap).contains("[NO ]"),
                "{}",
                footer_heading(&empty, *cap)
            );
        }
        assert!(empty[0].contains("set but empty"), "{}", empty[0]);

        let default = capability_footer_lines(DEFAULT_CAPS, None);
        assert!(
            default[0].contains("unset (default grant)"),
            "{}",
            default[0]
        );
    }

    /// Every command name the footer prints is a subcommand clap accepts.
    ///
    /// The name is kebab-cased out of the enum variant, and both capability
    /// surfaces use the same [`kebab_case`], so nothing that compares those
    /// two to each other can tell whether the result is typable. clap's own
    /// subcommand table is the independent answer: replacing `kebab_case`
    /// with `to_ascii_lowercase` makes the footer print `adddependency`,
    /// which is not a command anybody can run, and this fails on it.
    #[test]
    fn every_command_the_footer_prints_is_a_subcommand_clap_accepts() {
        use clap::CommandFactory;
        let cli = Cli::command();
        let accepted: std::collections::BTreeSet<String> = cli
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        let printed = footer_families();
        assert!(!printed.is_empty(), "the footer named no commands at all");
        for name in printed.keys() {
            assert!(
                accepted.contains(name),
                "the footer prints `{}`, which clap does not accept as a subcommand",
                name
            );
        }
    }

    /// No family summary names a command.
    ///
    /// The descriptions this feature replaced went wrong in exactly one way:
    /// they spelled commands out in prose — `plan` was "add work (add-feature,
    /// add-group, place it in the tree)" — and then stayed put while the gate
    /// moved. The list under each summary is generated, so the summary above
    /// it has to stay prose; a command name creeping back into one is a second
    /// place the boundary is written down, which is the whole defect.
    #[test]
    fn no_capability_summary_names_a_command() {
        use clap::CommandFactory;
        let cli = Cli::command();
        let commands: std::collections::BTreeSet<String> = cli
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        for cap in ALL_CAPS {
            for word in cap.summary().split_whitespace() {
                let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
                assert!(
                    !commands.contains(word),
                    "the {} summary names the command `{}`: {:?}",
                    cap.as_str(),
                    word,
                    cap.summary(),
                );
            }
        }
    }

    /// A spec that documents CLI surface has to be able to name a flag. Every
    /// free-text argument therefore accepts a value beginning with a dash;
    /// without `allow_hyphen_values` clap reads it as an unknown option and
    /// fails with "unexpected argument", which is opaque at the call site.
    #[test]
    fn free_text_args_accept_values_beginning_with_a_dash() {
        let parse = |argv: &[&str]| Cli::try_parse_from(argv).map(|c| c.command);

        match parse(&[
            "forgectl",
            "set-criteria",
            "f",
            "--criterion",
            "--push mirrors the branch",
        ]) {
            Ok(Commands::SetCriteria { criteria, .. }) => {
                assert_eq!(criteria, vec!["--push mirrors the branch".to_string()])
            }
            other => panic!(
                "set-criteria rejected a dash-leading criterion: {:?}",
                other.map(|c| command_name(&c))
            ),
        }

        match parse(&[
            "forgectl",
            "set-test-plan",
            "f",
            "--step",
            "-v output is checked",
        ]) {
            Ok(Commands::SetTestPlan { steps, .. }) => {
                assert_eq!(steps, vec!["-v output is checked".to_string()])
            }
            other => panic!(
                "set-test-plan rejected a dash-leading step: {:?}",
                other.map(|c| command_name(&c))
            ),
        }

        match parse(&[
            "forgectl",
            "set-handoff",
            "f",
            "--dry-run prints and mutates nothing",
        ]) {
            Ok(Commands::SetHandoff { handoff, .. }) => {
                assert_eq!(handoff, "--dry-run prints and mutates nothing")
            }
            other => panic!(
                "set-handoff rejected a dash-leading handoff: {:?}",
                other.map(|c| command_name(&c))
            ),
        }

        match parse(&["forgectl", "set-problem", "f", "--force is never used here"]) {
            Ok(Commands::SetProblem { problem, .. }) => {
                assert_eq!(problem, "--force is never used here")
            }
            other => panic!(
                "set-problem rejected a dash-leading problem: {:?}",
                other.map(|c| command_name(&c))
            ),
        }

        match parse(&[
            "forgectl",
            "add-feature",
            "f",
            "--push is unsupported today",
            "feature/f",
        ]) {
            Ok(Commands::AddFeature { problem, .. }) => {
                assert_eq!(problem, "--push is unsupported today")
            }
            other => panic!(
                "add-feature rejected a dash-leading problem: {:?}",
                other.map(|c| command_name(&c))
            ),
        }

        match parse(&[
            "forgectl",
            "add-group",
            "g",
            "--name",
            "-- the group",
            "--goal",
            "--all children",
        ]) {
            Ok(Commands::AddGroup { name, goal, .. }) => {
                assert_eq!(name, "-- the group");
                assert_eq!(goal, "--all children");
            }
            other => panic!(
                "add-group rejected dash-leading text: {:?}",
                other.map(|c| command_name(&c))
            ),
        }
    }

    /// Repeated flags still repeat, and later options still parse, once
    /// hyphen values are allowed — the risk of `allow_hyphen_values` is that
    /// it swallows the rest of the command line, so pin that it does not.
    #[test]
    fn hyphen_values_do_not_swallow_following_options() {
        let cli = Cli::try_parse_from([
            "forgectl",
            "--db",
            "/tmp/x.db",
            "set-criteria",
            "f",
            "--criterion",
            "--push mirrors it",
            "--criterion",
            "plain one",
        ])
        .expect("parse");
        assert_eq!(cli.db, Some(PathBuf::from("/tmp/x.db")));
        match cli.command {
            Commands::SetCriteria { id, criteria } => {
                assert_eq!(id, "f");
                assert_eq!(
                    criteria,
                    vec!["--push mirrors it".to_string(), "plain one".to_string()]
                );
            }
            other => panic!("wrong command: {}", command_name(&other)),
        }
    }

    fn plan_fixture() -> Database {
        let mut db = Database::new();
        db.add_feature(make_feature("base"));
        let mut dependent = make_feature("dependent");
        dependent.dependencies = vec!["base".to_string()];
        db.add_feature(dependent);
        let mut g = make_group("g1");
        g.children.push(GroupChild::Feature("base".to_string()));
        g.children
            .push(GroupChild::Feature("dependent".to_string()));
        db.add_group(g);
        db
    }

    /// The plan view must name every group and feature: an agent handed only
    /// this output has nothing else to consult.
    #[test]
    fn show_plan_covers_every_group_and_feature() {
        let db = plan_fixture();
        let roots = ordered_root_groups(&db).unwrap();
        assert_eq!(roots, vec!["g1".to_string()]);
        let listed: Vec<String> = db.groups["g1"]
            .children
            .iter()
            .filter_map(|c| match c {
                GroupChild::Feature(f) => Some(f.clone()),
                GroupChild::Group(_) => None,
            })
            .collect();
        assert_eq!(listed, vec!["base".to_string(), "dependent".to_string()]);
    }

    /// READY NOW renders the forge's own ordering rather than re-deriving one.
    /// It used to walk the group tree, which looked equivalent and was not: the
    /// tree knows nothing about bumps, so a bumped feature was handed out by
    /// select-next while the list still showed it in plan position. The
    /// ordering itself is tested in forge-core; what matters here is that this
    /// view asks for it instead of computing its own.
    #[test]
    fn ready_list_is_the_forges_ordering_not_a_local_one() {
        let db = plan_fixture();
        let ordered = db.ready_ordered(None, 0);
        assert_eq!(
            ordered.first().cloned(),
            db.select_next(None, 0),
            "the list an agent picks from must lead with what select-next returns"
        );
    }

    /// show-plan is a read-only query and stays ungated, like every other
    /// query — it exists to be the first thing anyone runs.
    #[test]
    fn show_plan_is_ungated_and_read_only() {
        let cmd = Commands::ShowPlan { json: false };
        assert_eq!(required_capability(&cmd), None);
        assert!(check_capability(&cmd, &[], None).is_ok());
    }

    /// A cycle in group dependencies is reported, not looped on.
    #[test]
    fn ordered_root_groups_reports_a_cycle_rather_than_hanging() {
        let mut db = Database::new();
        let mut a = make_group("a");
        a.depends_on = vec!["b".to_string()];
        let mut b = make_group("b");
        b.depends_on = vec!["a".to_string()];
        db.add_group(a);
        db.add_group(b);
        assert!(ordered_root_groups(&db).is_err());
    }

    /// The exit code *is* the answer, so each state must map to exactly the
    /// documented code. A caller that treats 128 as "dirty" would nag in
    /// every non-forgectl repo on the machine.
    #[test]
    fn tree_report_exit_codes_match_the_documented_contract() {
        let base = TreeReport {
            trunk: "main".to_string(),
            branch: Some("main".to_string()),
            dirty: Vec::new(),
            not_applicable: None,
        };
        assert_eq!(base.exit_code(), 0, "clean");
        assert_eq!(base.state(), "clean");

        let dirty = TreeReport {
            dirty: vec![("src/lib.rs".to_string(), vec!["tree-status".to_string()])],
            ..base.clone()
        };
        assert_eq!(dirty.exit_code(), 1, "dirty");
        assert_eq!(dirty.state(), "dirty");

        for reason in [
            NotApplicable::NotARepo,
            NotApplicable::NoDatabase,
            NotApplicable::LinkedWorktree,
            NotApplicable::OffTrunk,
        ] {
            let na = TreeReport {
                not_applicable: Some(reason.clone()),
                ..base.clone()
            };
            assert_eq!(na.exit_code(), 128, "{:?}", reason);
            assert_eq!(na.state(), "not-applicable");
        }
    }

    /// Dirty paths win over nothing: a report that is both not-applicable and
    /// carrying paths must still answer 128, since the paths are meaningless
    /// when the question does not apply.
    #[test]
    fn not_applicable_outranks_dirty_paths() {
        let r = TreeReport {
            trunk: "main".to_string(),
            branch: None,
            dirty: vec![("x".to_string(), vec![])],
            not_applicable: Some(NotApplicable::NotARepo),
        };
        assert_eq!(r.exit_code(), 128);
    }

    /// Reason tokens are a machine contract. Wording may change; these may not.
    #[test]
    fn not_applicable_tokens_are_stable() {
        assert_eq!(NotApplicable::NotARepo.token(), "not-a-repo");
        assert_eq!(NotApplicable::NoDatabase.token(), "no-database");
        assert_eq!(NotApplicable::LinkedWorktree.token(), "linked-worktree");
        assert_eq!(NotApplicable::OffTrunk.token(), "off-trunk");
        for r in [
            NotApplicable::NotARepo,
            NotApplicable::NoDatabase,
            NotApplicable::LinkedWorktree,
            NotApplicable::OffTrunk,
        ] {
            assert!(!r.explain().is_empty(), "{:?} has no explanation", r);
        }
    }

    /// tree-status answers a question; it must never write.
    #[test]
    fn tree_status_is_ungated_and_read_only() {
        for cmd in [
            Commands::TreeStatus {
                porcelain: false,
                json: false,
            },
            Commands::TreeStatus {
                porcelain: true,
                json: false,
            },
        ] {
            assert_eq!(required_capability(&cmd), None);
            assert!(check_capability(&cmd, &[], None).is_ok());
        }
    }

    /// --porcelain and --json ask for the same content in two forms; taking
    /// both is a caller bug, and clap should say so rather than silently
    /// picking one.
    #[test]
    fn porcelain_and_json_conflict() {
        use clap::Parser;
        let err = Cli::try_parse_from(["forgectl", "tree-status", "--porcelain", "--json"]);
        assert!(err.is_err(), "clap accepted both flags");
    }

    /// Each form parses on its own.
    #[test]
    fn tree_status_flags_parse_individually() {
        use clap::Parser;
        for args in [
            vec!["forgectl", "tree-status"],
            vec!["forgectl", "tree-status", "--porcelain"],
            vec!["forgectl", "tree-status", "--json"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{:?} rejected", args);
        }
    }

    #[test]
    fn command_name_matches_the_clap_spelling() {
        assert_eq!(command_name(&Commands::ShowReady), "show-ready");
        assert_eq!(
            command_name(&Commands::AddDependency {
                feature: "a".into(),
                depends_on: "b".into()
            }),
            "add-dependency"
        );
        assert_eq!(
            command_name(&Commands::SetGroupScoutFeature {
                group_id: "g".into(),
                feature_id: None
            }),
            "set-group-scout-feature"
        );
    }

    // --- resolve_db_path ---

    // These tests move the process's current directory, so they have to run
    // one at a time even under parallel test execution.
    static CWD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_cwd() -> std::sync::MutexGuard<'static, ()> {
        CWD.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sh(dir: &Path, script: &str) {
        let out = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .output()
            .expect("failed to run shell");
        assert!(
            out.status.success(),
            "`{}` failed: {}",
            script,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The directory every fixture below that needs siblings lives under.
    fn per_process_root() -> PathBuf {
        std::env::temp_dir().join(format!("forgectl-lib-tests-{}", std::process::id()))
    }

    /// A git repo with one commit, ready to have a linked worktree added onto it.
    ///
    /// Under a parent directory of this *process's* own, not straight in the
    /// system temp directory, because several of these tests derive a sibling
    /// path from `repo.parent()` — a linked worktree, a bare origin, the
    /// derived `.plan` store — and those siblings have to be private to the
    /// process too. Two copies of this test binary at once is the ordinary
    /// case here: this repository is worked on in several worktrees, and two
    /// agents running the same gate were deleting each other's fixtures.
    fn init_repo(name: &str) -> PathBuf {
        let root = per_process_root().join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // `commit.gpgsign false` for the same reason the plan store's own
        // bootstrap sets it (see `plan::bootstrap`): a developer whose global
        // config turns signing on gets a fixture that either fails outright or
        // blocks on a passphrase prompt. Leaving it out would trade the
        // ambient input this helper exists to remove — the working tree the
        // suite happens to stand in — for a different one, which is not a
        // fix.
        sh(
            &root,
            "git init -qb main && git config user.email t@t.t && git config user.name t \
             && git config commit.gpgsign false",
        );
        sh(
            &root,
            "echo one > tracked.txt && git add -A && git commit -qm init",
        );
        root
    }

    fn in_dir<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir).unwrap();
        let out = f();
        std::env::set_current_dir(previous).unwrap();
        out
    }

    /// Run `f` standing in a fresh, clean, single-commit git repo on `main`.
    ///
    /// `ensure-worktree`, `select-next`, `select-batch` and `tick` all begin
    /// with [`refuse_on_dirty_trunk`], which asks git about the *process's*
    /// working directory. Under `cargo test` that is whatever checkout the suite was
    /// launched from, so the answer depended on the state of the repo being
    /// worked on rather than on anything the test set up: a leftover `pb.log`
    /// sitting untracked in the tree made every one of these commands refuse,
    /// and the claim assertions failed for a reason unrelated to claiming.
    /// Because `cargo test --workspace` is this repo's configured CI command,
    /// that was a false red on the merge gate rather than mere untidiness.
    ///
    /// The fixture is on `main` and clean, which is exactly the case
    /// `refuse_on_dirty_trunk` lets through — `Database::new()` resolves trunk
    /// to `main` with no config, and `init_repo` runs `git init -qb main`, so
    /// the branch matches and the working tree probe finds nothing. Its dirty
    /// twin is covered by `select_next_refuses_on_a_dirty_trunk` below, so
    /// standing in a clean fixture hides no behaviour: the refusal is still
    /// asserted, just against a tree the suite owns.
    ///
    /// Passing `allow_dirty: true` instead was the cheaper alternative and it
    /// loses: it would silence the probe in tests while leaving the real
    /// default path — the one every caller takes — unexercised by any of them.
    fn in_clean_trunk<T>(name: &str, f: impl FnOnce() -> T) -> T {
        let _guard = lock_cwd();
        let repo = init_repo(name);
        let out = in_dir(&repo, f);
        let _ = std::fs::remove_dir_all(&repo);
        out
    }

    /// The behaviour `in_clean_trunk` must not have swept away: an untracked
    /// file on trunk makes `select-next` refuse rather than hand out work,
    /// because starting on a dirty base strands those edits where no branch
    /// carries them.
    ///
    /// The dirt is a file this test writes into its own fixture, never the
    /// suite's own checkout — that is the whole point of the fixture.
    #[test]
    fn select_next_refuses_on_a_dirty_trunk() {
        let _guard = lock_cwd();
        let repo = init_repo("forgectl-lib-dirty-trunk-test");
        std::fs::write(repo.join("stray.txt"), "untracked\n").unwrap();

        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let refused = in_dir(&repo, || {
            execute_command(
                &mut db,
                Commands::SelectNext {
                    allow_dirty: false,
                    claim: true,
                },
                Some("agent-1"),
                1_000,
            )
        });
        assert_eq!(
            refused.exit_code(),
            EXIT_REFUSED,
            "an untracked file on trunk must stop select-next handing out work"
        );
        assert!(
            db.features["a"].claimed_by.is_none(),
            "a refused select must not have claimed anything"
        );

        // And `--allow-dirty` is the documented override, on the same tree.
        let dirty = in_dir(&repo, || {
            execute_command(
                &mut db,
                Commands::SelectNext {
                    allow_dirty: true,
                    claim: true,
                },
                Some("agent-1"),
                1_000,
            )
            .is_dirty()
        });
        assert!(dirty, "--allow-dirty must get past the same tree");
        assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A configuration where no layer names a plan store, so the sibling
    /// derivation is what has to answer.
    fn no_plan_path() -> forge_core::config::Config {
        forge_core::config::Config::default()
    }

    /// A configuration whose `plan_path` was supplied by one named layer.
    fn plan_path_at(layer: Layer, path: &str) -> forge_core::config::Config {
        forge_core::config::Config {
            plan_path: Resolved {
                value: Some(PathBuf::from(path)),
                layer,
            },
            ..Default::default()
        }
    }

    /// An explicit `--db` must never be second-guessed by git resolution —
    /// every existing caller that already passes `--db` has to keep working
    /// exactly as before, worktree or not.
    #[test]
    fn explicit_db_wins_over_git_resolution() {
        let _guard = lock_cwd();
        let repo = init_repo("forgectl-lib-explicit-db-test");
        let resolved = in_dir(&repo, || {
            resolve_db_path(&plan_path_at(Layer::Flag, "/tmp/explicit.plan"))
        });
        assert_eq!(resolved, PathBuf::from("/tmp/explicit.plan"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// `--db` is the flag layer of the same `plan_path` key the project file
    /// can set, so it has to beat the file as well as the derivation.
    ///
    /// The precedence chain is run rather than assumed: handing
    /// `resolve_db_path` a value already stamped `Layer::Flag` asserts nothing
    /// about which layer would have won, because `resolve_db_path` never looks
    /// at the layer — it is `config::resolve` that decides, and it is
    /// `config::resolve` that has to be asked.
    #[test]
    fn explicit_db_wins_over_the_project_files_plan_path() {
        use forge_core::config::{Env, Overrides, ProjectConfig};

        let project = ProjectConfig {
            plan_path: "../filed.plan".to_string(),
            ..Default::default()
        };
        let root = Path::new("/srv/code/proj");
        let resolve = |flags: Overrides, env: Env| {
            forge_core::config::resolve(&flags, &env, Some(&project), None, Some(root)).unwrap()
        };

        let filed = resolve(Overrides::default(), Env::default());
        assert_eq!(filed.plan_path.layer, Layer::Project);
        assert_eq!(
            resolve_db_path(&filed),
            PathBuf::from("/srv/code/proj/../filed.plan")
        );

        let envish = resolve(
            Overrides::default(),
            Env::from_pairs(&[("FORGECTL_DB", "/tmp/envish.plan")]),
        );
        assert_eq!(envish.plan_path.layer, Layer::Env);
        assert_eq!(resolve_db_path(&envish), PathBuf::from("/tmp/envish.plan"));

        let flagged = resolve(
            Overrides {
                trunk: None,
                plan_path: Some(PathBuf::from("/tmp/explicit.plan")),
            },
            Env::from_pairs(&[("FORGECTL_DB", "/tmp/envish.plan")]),
        );
        assert_eq!(flagged.plan_path.layer, Layer::Flag);
        assert_eq!(
            resolve_db_path(&flagged),
            PathBuf::from("/tmp/explicit.plan"),
            "the flag has to beat both the environment and the file"
        );
    }

    /// A project file that names the store displaces the sibling derivation —
    /// the point being that a fresh clone on a second host finds the same
    /// ledger without being told where it is.
    #[test]
    fn the_project_files_plan_path_beats_the_sibling_derivation() {
        let _guard = lock_cwd();
        let repo = init_repo("forgectl-lib-plan-path-test");
        std::fs::write(
            repo.join(forge_core::config::PROJECT_CONFIG_NAME),
            "plan_path: '../custom.plan'\n",
        )
        .unwrap();

        let (config, derived) = in_dir(&repo, || {
            let config =
                forge_core::config::resolve_from_process(&forge_core::config::Overrides::default())
                    .unwrap();
            let derived = resolve_db_path(&no_plan_path());
            (config, derived)
        });
        let root = config.project_root.clone().unwrap();

        assert_eq!(config.plan_path.layer, Layer::Project);
        assert_eq!(resolve_db_path(&config), root.join("../custom.plan"));
        assert_ne!(
            resolve_db_path(&config),
            derived,
            "naming the store must actually displace the derived sibling"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The failure this fix targets: `forgectl ensure-worktree` checks a feature
    /// out into a linked worktree that has no store of its own, so resolving
    /// the default there must still land on the main checkout's store rather
    /// than forking a new, empty one.
    #[test]
    fn linked_worktree_resolves_to_the_main_checkouts_database() {
        let _guard = lock_cwd();
        let repo = init_repo("forgectl-lib-worktree-db-test");
        let wt = repo
            .parent()
            .unwrap()
            .join("forgectl-lib-worktree-db-test-wt");
        // The worktree lives beside the repo rather than inside it, so
        // `init_repo`'s own cleanup does not reach it: one run that fails
        // before the removal at the end leaves the directory behind, and
        // `git worktree add` then refuses on every later run on that machine.
        // Cleared up front, the way `init_repo` clears the repo.
        let _ = std::fs::remove_dir_all(&wt);
        sh(
            &repo,
            "git worktree add -q ../forgectl-lib-worktree-db-test-wt -b feature/w main",
        );

        let from_main = in_dir(&repo, || resolve_db_path(&no_plan_path()));
        let from_wt = in_dir(&wt, || resolve_db_path(&no_plan_path()));

        let expected = std::fs::canonicalize(repo.parent().unwrap())
            .unwrap()
            .join("forgectl-lib-worktree-db-test.plan");
        assert_eq!(from_main, expected);
        assert_eq!(
            from_wt, expected,
            "the worktree must resolve to the main checkout's store, not its own"
        );

        let _ = std::fs::remove_dir_all(&wt);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A `git clone --bare` + `git worktree add` layout: the shared object
    /// store has no ".git" subdirectory to climb out of, so anchoring there
    /// must use the bare repo's own directory rather than its parent — two
    /// sibling bare repos (`~/repos/a.git`, `~/repos/b.git`) sharing a parent
    /// directory must not collide on the same store. The trailing `.git` then
    /// comes off the stem, so `proj.git` anchors `proj.plan`.
    #[test]
    fn bare_repo_worktree_anchors_on_the_bare_dir_not_its_parent() {
        let _guard = lock_cwd();
        let root =
            std::env::temp_dir().join(format!("forgectl-lib-bare-db-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bare = root.join("proj.git");
        sh(&root, "git init -qb main --bare proj.git");
        sh(&bare, "git worktree add -q ../wt -b main-checkout");
        let wt = root.join("wt");

        let expected = std::fs::canonicalize(&root).unwrap().join("proj.plan");
        let from_wt = in_dir(&wt, || resolve_db_path(&no_plan_path()));
        assert_eq!(
            from_wt, expected,
            "must anchor on the bare repo itself, not one level above it"
        );
        assert_ne!(
            from_wt,
            std::fs::canonicalize(&root).unwrap().join("proj.git.plan"),
            "the trailing .git must come off the stem"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Outside any git repo there is no common dir to anchor on, so
    /// resolution has to fall back to `.forgectl.plan` rather than erroring
    /// out — and to `.forgectl.plan` in the directory the command was run in,
    /// named as such. The bare name was handed to `git -C .forgectl.plan` in a
    /// child process already started inside `.forgectl.plan`, so the
    /// documented default store of every non-git project refused every save
    /// with `fatal: cannot change to '.forgectl.plan'`.
    #[test]
    fn non_git_directory_falls_back_to_the_default_store_in_that_directory() {
        let _guard = lock_cwd();
        let dir = std::env::temp_dir().join(format!(
            "forgectl-lib-non-git-db-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let resolved = in_dir(&dir, || resolve_db_path(&no_plan_path()));
        assert_eq!(
            resolved,
            std::fs::canonicalize(&dir).unwrap().join(".forgectl.plan")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- the forge-managed oracle ---

    /// A store directory with a plan in it, at a path nothing else is using.
    fn scratch_store(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "forgectl-lib-oracle-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("store.plan")
    }

    /// Commits on the plan branch of `store`'s bare repo.
    fn plan_commit_count(store: &Path) -> usize {
        let bare = forge_core::plan::bare_dir(store);
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&bare)
            .current_dir(&bare)
            .args(["log", "--oneline", "refs/heads/plan"])
            .output()
            .expect("failed to run git");
        assert!(
            out.status.success(),
            "git log failed in {}: {}",
            bare.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).lines().count()
    }

    /// The oracle that decides whether this repo is forge-managed at all, and
    /// the reason it is `is_managed` rather than `Path::exists()`.
    ///
    /// `tree-status` answers "not applicable" — exit 128 — when there is no
    /// plan, and the Stop hook keys off exactly that: a 1 means "trunk is
    /// dirty, you have stranded work" and blocks the session from ending. The
    /// store used to be a file, so `exists()` was a fair question. It is a
    /// directory now, and `exists()` is true of any empty or half-built one,
    /// which would flip every unrelated repository on the machine from 128 to
    /// 1 the moment a directory appeared beside it. `<P>/plan.yaml` being a
    /// regular file is the only thing that means there is a plan here.
    #[test]
    fn an_unmanaged_store_path_reports_no_database_and_exit_128() {
        let store = scratch_store("unmanaged");
        let parent = store.parent().unwrap().to_path_buf();

        // Nothing there at all: the resolved sibling of a code repo that has
        // never been forge-managed.
        assert!(!forge_core::plan::is_managed(&store));

        // The trap `exists()` falls into: a directory sits at the store path
        // but holds no plan. Bootstrapping passes through this state, and so
        // does any stray directory a human or another tool left behind.
        std::fs::create_dir_all(&store).unwrap();
        assert!(
            store.exists(),
            "the fixture is only interesting if it exists"
        );
        assert!(
            !forge_core::plan::is_managed(&store),
            "an empty directory is not a plan — this is the exists() bug"
        );

        // A directory whose plan.yaml is itself a directory is not a plan
        // either: the check is "regular file", not "path present".
        std::fs::create_dir_all(store.join("plan.yaml")).unwrap();
        assert!(!forge_core::plan::is_managed(&store));
        std::fs::remove_dir_all(store.join("plan.yaml")).unwrap();

        // And a real store, written by a real save, is.
        let _ = std::fs::remove_dir_all(&store);
        Database::new().save(&store).unwrap();
        assert!(forge_core::plan::is_managed(&store));

        // The half of the contract that lives in the report: whichever way the
        // oracle answers, "no database" has to come out as 128 and never 1.
        let absent = TreeReport {
            trunk: "main".to_string(),
            branch: Some("main".to_string()),
            dirty: Vec::new(),
            not_applicable: Some(NotApplicable::NoDatabase),
        };
        assert_eq!(absent.exit_code(), 128);
        assert_eq!(absent.state(), "not-applicable");
        assert_eq!(
            absent.not_applicable.as_ref().unwrap().token(),
            "no-database"
        );

        // A managed repo with uncommitted work is the case 128 must not be
        // confused with — that one is a 1, and it is the one that blocks.
        let dirty = TreeReport {
            trunk: "main".to_string(),
            branch: Some("main".to_string()),
            dirty: vec![("src/lib.rs".to_string(), Vec::new())],
            not_applicable: None,
        };
        assert_eq!(dirty.exit_code(), 1);

        let _ = std::fs::remove_dir_all(&parent);
    }

    /// Outside a git repo, and inside one that has no plan, resolution lands
    /// on a path that is not managed — so `tree-status` takes the 128 branch
    /// in both, which is what keeps the Stop hook from blocking a session in
    /// every non-forgectl repository on the machine.
    #[test]
    fn neither_a_bare_directory_nor_a_plain_repo_looks_forge_managed() {
        let _guard = lock_cwd();

        let scratch = std::env::temp_dir().join(format!(
            "forgectl-lib-oracle-scratch-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let resolved = in_dir(&scratch, || resolve_db_path(&no_plan_path()));
        assert_eq!(
            resolved,
            std::fs::canonicalize(&scratch)
                .unwrap()
                .join(".forgectl.plan")
        );
        // Asked from here rather than from inside `scratch`: a resolved store
        // path names one directory, so every question about it has one answer
        // wherever it is asked. While the fallback was the bare name, this
        // oracle answered about whichever directory the caller happened to
        // stand in.
        assert!(
            !forge_core::plan::is_managed(&resolved),
            "a scratch directory is not forge-managed"
        );

        let repo = init_repo("forgectl-lib-oracle-repo");
        let resolved = in_dir(&repo, || resolve_db_path(&no_plan_path()));
        assert!(
            !forge_core::plan::is_managed(&resolved),
            "a git repo with no plan store is not forge-managed: {}",
            resolved.display()
        );

        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The first mutating command in a repo that has no store bootstraps one
    /// and records the change as a single commit — not one for the bootstrap's
    /// contents and another for the feature, and not one per file written.
    #[test]
    fn add_feature_with_no_store_bootstraps_it_and_commits_once() {
        let store = scratch_store("add-feature");
        let parent = store.parent().unwrap().to_path_buf();

        // Loading a store that is not there creates nothing.
        let mut db = Database::load(&store).unwrap();
        assert!(!store.exists());

        let dirty = execute_command(
            &mut db,
            Commands::AddFeature {
                id: "a".to_string(),
                problem: "p".to_string(),
                branch_name: "feature/a".to_string(),
                status: FeatureStatus::Proposed,
                acceptance_criteria: vec!["c".to_string()],
                test_plan: vec!["t".to_string()],
                agent_handoff: String::new(),
                kind: FeatureKind::Feature,
                risk: 5,
                touchpoints: Vec::new(),
                test_surfaces: Vec::new(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(dirty, "add-feature must ask to be saved");
        db.save(&store).unwrap();

        assert!(forge_core::plan::is_managed(&store));
        assert!(store.join("features/a.yaml").is_file());
        // Two: the bootstrap's own empty initial commit, then this one.
        assert_eq!(plan_commit_count(&store), 2);

        let _ = std::fs::remove_dir_all(&parent);
    }

    /// `add-feature` refuses an id that could not be a file name, before the
    /// feature is in the database at all.
    ///
    /// The id becomes `features/<id>.yaml`, so `../../pwned` used to render a
    /// path that resolved *above* the store: the file landed outside the
    /// checkout, `git add -A` saw nothing, the save reported success and the
    /// feature was gone on the next load. `plan::schema::render` is the
    /// backstop that no caller can go around; this is the message a human
    /// actually reads, and it arrives before anything happens.
    #[test]
    fn add_feature_refuses_an_id_that_is_not_a_file_name() {
        let mut db = Database::new();
        for hostile in ["../../pwned", "sub/nested", "..", ".hidden", "-flag"] {
            let dirty = execute_command(
                &mut db,
                Commands::AddFeature {
                    id: hostile.to_string(),
                    problem: "p".to_string(),
                    branch_name: "feature/x".to_string(),
                    status: FeatureStatus::Proposed,
                    acceptance_criteria: vec!["c".to_string()],
                    test_plan: vec!["t".to_string()],
                    agent_handoff: String::new(),
                    kind: FeatureKind::Feature,
                    risk: 5,
                    touchpoints: Vec::new(),
                    test_surfaces: Vec::new(),
                },
                None,
                0,
            )
            .is_dirty();
            assert!(!dirty, "'{hostile}' must not ask to be saved");
            assert!(
                db.features.is_empty(),
                "'{hostile}' was added to the database anyway"
            );
        }

        // And the ordinary kebab-case id every real feature uses still works.
        let dirty = execute_command(
            &mut db,
            Commands::AddFeature {
                id: "plan-file-format".to_string(),
                problem: "p".to_string(),
                branch_name: "feature/plan-file-format".to_string(),
                status: FeatureStatus::Proposed,
                acceptance_criteria: vec!["c".to_string()],
                test_plan: vec!["t".to_string()],
                agent_handoff: String::new(),
                kind: FeatureKind::Feature,
                risk: 5,
                touchpoints: Vec::new(),
                test_surfaces: Vec::new(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(dirty);
        assert!(db.features.contains_key("plan-file-format"));
    }

    /// The same guard on `add-group`, which reaches the store through a
    /// different render path.
    #[test]
    fn add_group_refuses_an_id_that_is_not_a_file_name() {
        let mut db = Database::new();
        let dirty = execute_command(
            &mut db,
            Commands::AddGroup {
                id: "../../pwned".to_string(),
                name: "Escape".to_string(),
                goal: "g".to_string(),
                completion: "all".to_string(),
                n_of_m: None,
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty, "a hostile group id must not ask to be saved");
        assert!(db.groups.is_empty());
    }

    /// `forgectl status` reads. It must not run a single git process against the
    /// plan repo — no fetch, no log, no rev-parse — because it is on the hot
    /// path of every prompt and every hook, and because a read that shells out
    /// to the plan repo is a read that can fail for reasons that have nothing
    /// to do with the plan.
    ///
    /// Counted on the plan store's own shim, which is why the counter there is
    /// compiled unconditionally: this assertion lives in a different crate.
    /// It is thread-local, so the parallel tests bootstrapping their own
    /// stores alongside this one cannot contribute to it.
    ///
    /// `load_with_config` rather than `load`, because that is what `run()`
    /// calls: resolving the configuration layers costs one `git rev-parse` in
    /// the *code* repo, and `run()` has already spent it — along with the one
    /// `resolve_plan_path` spends — before it reaches the point this window
    /// begins at. What must stay at zero is git against the plan store, and
    /// counting from here is what isolates that.
    #[test]
    fn status_makes_no_git_calls_against_the_plan_repo() {
        let store = scratch_store("status");
        let parent = store.parent().unwrap().to_path_buf();

        let mut seed = Database::new();
        seed.add_feature(make_feature("a"));
        seed.save(&store).unwrap();

        let before = forge_core::plan::git::spawn_count();
        let mut db =
            Database::load_with_config(&store, forge_core::config::Config::default()).unwrap();
        let dirty = execute_command(&mut db, Commands::StatusSummary, None, 0).is_dirty();
        assert!(!dirty, "a status summary must not ask to be saved");
        assert_eq!(
            forge_core::plan::git::spawn_count(),
            before,
            "loading a store and printing status spawned git against the plan repo"
        );

        let _ = std::fs::remove_dir_all(&parent);
    }

    // --- merge-feature: push behavior ---
    //
    // These exercise merge-feature's own push of trunk, the behavior moved
    // in from the plugin's PostToolUse hook so it fires for every caller
    // (workctl subprocesses included), not just Bash commands Claude runs
    // directly.

    /// A repo on trunk `main` with a ready `feature/<id>` branch one commit
    /// ahead, plus a `Database` whose "id" feature is merge-ready. Mirrors
    /// what `merge-feature` expects to find in both git and the plan.
    ///
    /// `branch_sha`/`ci_head_sha`/`review_head_sha` are stamped from the real
    /// commit the branch was just given, read back with `git rev-parse`
    /// rather than left at `make_mergeable_feature`'s placeholder: once
    /// `merge-feature` re-resolves the branch's actual tip immediately before
    /// merging (`ci-results-keyed-by-config` AC3), a fixture whose recorded
    /// sha never matched the real one would refuse every merge in this block,
    /// not just the one test that means to provoke that refusal.
    fn repo_with_ready_feature(name: &str, id: &str) -> (PathBuf, Database) {
        let repo = init_repo(name);
        sh(&repo, &format!(
            "git checkout -qb feature/{id} && echo work > work.txt && git add -A && git commit -qm work && git checkout -q main"
        ));
        let real_sha = in_dir(&repo, || forge_git::git_head_sha(&format!("feature/{id}")))
            .expect("feature branch must have a resolvable tip");
        let mut f = make_mergeable_feature(id);
        f.branch_sha = Some(real_sha.clone());
        f.ci_head_sha = Some(real_sha.clone());
        f.review_head_sha = Some(real_sha);
        let mut db = Database::new();
        db.add_feature(f);
        (repo, db)
    }

    /// The motivating fix: with an `origin` configured, a successful merge
    /// pushes trunk itself — true for any caller, not just Bash commands run
    /// directly by Claude Code, which is what the old plugin hook was blind to.
    #[test]
    fn merge_feature_pushes_trunk_when_origin_is_configured() {
        let _guard = lock_cwd();
        let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-push-test", "a");
        let origin = repo
            .parent()
            .unwrap()
            .join("forgectl-lib-merge-push-test-origin.git");
        sh(&repo, &format!("git init -q --bare {}", origin.display()));
        sh(
            &repo,
            &format!("git remote add origin {}", origin.display()),
        );

        let dirty = in_dir(&repo, || {
            execute_command(
                &mut db,
                Commands::MergeFeature {
                    id: "a".to_string(),
                    no_push: false,
                },
                None,
                0,
            )
            .is_dirty()
        });

        assert!(dirty);
        assert_eq!(db.features["a"].status, FeatureStatus::Merged);
        let remote_main = forge_git::run_in(
            "git",
            &["ls-remote", origin.to_str().unwrap(), "main"],
            repo.to_str(),
        );
        assert!(
            remote_main.exit_ok && !remote_main.stdout.trim().is_empty(),
            "origin should have received the pushed main branch"
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&origin);
    }

    /// Reaching trunk ends the claim. Left set, it outlives the work: every
    /// merged feature in a long-lived plan goes on naming the agent that took
    /// it, and a reader has no way to tell that from a live hold.
    #[test]
    fn merge_feature_releases_the_claim() {
        let _guard = lock_cwd();
        let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-claim-test", "a");
        if let Some(f) = db.get_feature_mut("a") {
            f.claimed_by = Some("agent-1".to_string());
            f.claimed_at = Some(1_000);
        }

        let dirty = in_dir(&repo, || {
            execute_command(
                &mut db,
                Commands::MergeFeature {
                    id: "a".to_string(),
                    no_push: true,
                },
                None,
                1_000,
            )
            .is_dirty()
        });

        assert!(dirty);
        assert_eq!(db.features["a"].status, FeatureStatus::Merged);
        assert_eq!(
            db.features["a"].claimed_by, None,
            "a merged feature must not still name a holder"
        );
        assert_eq!(db.features["a"].claimed_at, None);
        assert_eq!(claim_state(&db.features["a"], 1_000), ClaimState::Unclaimed);

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// No `origin` at all must not be silent about it (the old hook's silent
    /// skip was part of why "did it push or not" was confusing) but it must
    /// still leave the merge itself fully succeeded.
    #[test]
    fn merge_feature_with_no_origin_skips_push_but_still_merges() {
        let _guard = lock_cwd();
        let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-noorigin-test", "a");

        let dirty = in_dir(&repo, || {
            execute_command(
                &mut db,
                Commands::MergeFeature {
                    id: "a".to_string(),
                    no_push: false,
                },
                None,
                0,
            )
            .is_dirty()
        });

        assert!(dirty);
        assert_eq!(db.features["a"].status, FeatureStatus::Merged);
        let branch_gone = in_dir(&repo, || !forge_git::git_branch_exists("feature/a"));
        assert!(branch_gone, "feature branch should be deleted after merge");

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// `--no-push` must keep a merge fully local even when a perfectly good
    /// origin exists — otherwise there would be no way to merge without
    /// touching the network.
    #[test]
    fn merge_feature_no_push_flag_skips_push_even_with_origin() {
        let _guard = lock_cwd();
        let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-nopush-test", "a");
        let origin = repo
            .parent()
            .unwrap()
            .join("forgectl-lib-merge-nopush-test-origin.git");
        sh(&repo, &format!("git init -q --bare {}", origin.display()));
        sh(
            &repo,
            &format!("git remote add origin {}", origin.display()),
        );

        let dirty = in_dir(&repo, || {
            execute_command(
                &mut db,
                Commands::MergeFeature {
                    id: "a".to_string(),
                    no_push: true,
                },
                None,
                0,
            )
            .is_dirty()
        });

        assert!(dirty);
        assert_eq!(db.features["a"].status, FeatureStatus::Merged);
        let remote_refs = forge_git::run_in(
            "git",
            &["ls-remote", origin.to_str().unwrap()],
            repo.to_str(),
        );
        assert!(
            remote_refs.exit_ok && remote_refs.stdout.trim().is_empty(),
            "--no-push must not push anything, but origin has: {}",
            remote_refs.stdout
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&origin);
    }

    /// A push that fails (origin pointing nowhere real) must not undo the
    /// merge: the merge already happened locally, and that has to stay true
    /// regardless of network state.
    #[test]
    fn merge_feature_survives_a_push_failure() {
        let _guard = lock_cwd();
        let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-pushfail-test", "a");
        sh(
            &repo,
            "git remote add origin /nonexistent/does-not-exist.git",
        );

        let dirty = in_dir(&repo, || {
            execute_command(
                &mut db,
                Commands::MergeFeature {
                    id: "a".to_string(),
                    no_push: false,
                },
                None,
                0,
            )
            .is_dirty()
        });

        assert!(dirty, "the local merge must still count as a change");
        assert_eq!(db.features["a"].status, FeatureStatus::Merged);
        let branch_gone = in_dir(&repo, || !forge_git::git_branch_exists("feature/a"));
        assert!(
            branch_gone,
            "feature branch should still be deleted despite the push failure"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// `ci-results-keyed-by-config` AC3, the re-verify-at-merge fix: this
    /// actually races a branch update against a `merge-feature` call rather
    /// than unit-testing a bare comparison. `db` is gated against the branch
    /// tip `repo_with_ready_feature` recorded; before `merge-feature` runs, a
    /// *second* actor pushes a new, ungated commit onto `feature/a` — the
    /// same shape as another node's sync landing a commit, or a human
    /// force-pushing, between when the gates were evaluated and when this
    /// call reaches its `git merge`. Without the fix `git merge feature/a`
    /// merges whatever the branch happens to point at *now*, gated or not;
    /// with it, `merge-feature` must refuse by name rather than launder an
    /// ungated commit onto trunk.
    #[test]
    fn merge_feature_refuses_when_the_branch_moved_since_the_gate_ran() {
        let _guard = lock_cwd();
        let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-race-test", "a");
        let gated_sha = db.features["a"].branch_sha.clone();

        // The race: a commit lands on `feature/a` that `db` never gated.
        sh(
            &repo,
            "git checkout -q feature/a && echo race > race.txt && git add -A && \
             git commit -qm race && git checkout -q main",
        );
        let raced_sha = in_dir(&repo, || forge_git::git_head_sha("feature/a")).unwrap();
        assert_ne!(
            gated_sha,
            Some(raced_sha),
            "the race must actually move the branch tip"
        );

        let dirty = in_dir(&repo, || {
            execute_command(
                &mut db,
                Commands::MergeFeature {
                    id: "a".to_string(),
                    no_push: true,
                },
                None,
                0,
            )
            .is_dirty()
        });

        assert!(!dirty, "a refused merge must not be reported as a change");
        assert_ne!(
            db.features["a"].status,
            FeatureStatus::Merged,
            "the ungated commit must not have been merged"
        );
        let main_log = in_dir(&repo, || {
            forge_git::run("git", &["log", "--oneline", "-1", "main"]).stdout
        });
        assert!(
            !main_log.contains("merge: a"),
            "trunk must not have advanced: {}",
            main_log
        );
        let branch_still_there = in_dir(&repo, || forge_git::git_branch_exists("feature/a"));
        assert!(
            branch_still_there,
            "a refused merge must not delete the feature branch"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    // --- backup: the manual push ---
    //
    // `backup` is the manual half of the push `merge-feature` does
    // automatically, and it runs the same `forge_git::git_push_to_origin`.
    // These exercise the report rather than the command arm: the arm ends in
    // `std::process::exit` on failure, which would end the test harness too.

    /// A repo whose trunk is deliberately not called `main`, with a bare repo
    /// beside it as `origin`. `main` does not exist at all, so a push that
    /// assumed the name rather than resolving it cannot pass by accident.
    fn repo_with_named_trunk(name: &str, trunk: &str) -> (PathBuf, PathBuf) {
        let repo = init_repo(name);
        sh(&repo, &format!("git branch -m main {}", trunk));
        let origin = repo.parent().unwrap().join(format!("{}-origin.git", name));
        let _ = std::fs::remove_dir_all(&origin);
        sh(&repo, &format!("git init -q --bare {}", origin.display()));
        sh(
            &repo,
            &format!("git remote add origin {}", origin.display()),
        );
        (repo, origin)
    }

    fn db_with_configured_trunk(trunk: &str) -> Database {
        let mut db = Database::new();
        db.set_config(forge_core::config::Config {
            trunk: Resolved {
                value: trunk.to_string(),
                layer: Layer::Project,
            },
            ..Default::default()
        });
        db
    }

    /// Criterion 1: `backup` resolves the trunk through the config layer
    /// itself. The old plugin prompt made the caller run `show-default-branch`
    /// and compose the push, which only worked for one caller.
    #[test]
    fn backup_pushes_the_configured_trunk_rather_than_a_hardcoded_main() {
        let _guard = lock_cwd();
        let (repo, origin) = repo_with_named_trunk("forgectl-backup-trunk-test", "trunk");
        let db = db_with_configured_trunk("trunk");

        let report = in_dir(&repo, || backup(&db, None));

        assert_eq!(report.exit_code(), 0, "{}", report.message());
        assert_eq!(report.message(), "pushed origin/trunk");
        let pushed = forge_git::run_in(
            "git",
            &["ls-remote", origin.to_str().unwrap(), "trunk"],
            repo.to_str(),
        );
        assert!(
            pushed.exit_ok && !pushed.stdout.trim().is_empty(),
            "origin should hold the configured trunk, not something called main"
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&origin);
    }

    /// Criterion 2: the optional argument is what replaces
    /// `FORGECTL_BACKUP_BRANCH` — backing up a long-running feature branch
    /// that is nowhere near merge-ready.
    #[test]
    fn backup_pushes_a_named_branch_instead_of_the_trunk() {
        let _guard = lock_cwd();
        let (repo, origin) = repo_with_named_trunk("forgectl-backup-named-test", "trunk");
        sh(
            &repo,
            "git checkout -qb feature/long && echo work > work.txt && git add -A && git commit -qm work",
        );
        let db = db_with_configured_trunk("trunk");

        let report = in_dir(&repo, || backup(&db, Some("feature/long".to_string())));

        assert_eq!(report.exit_code(), 0, "{}", report.message());
        let pushed = forge_git::run_in(
            "git",
            &["ls-remote", origin.to_str().unwrap(), "feature/long"],
            repo.to_str(),
        );
        assert!(
            pushed.exit_ok && !pushed.stdout.trim().is_empty(),
            "origin should hold the branch that was named"
        );
        let trunk_pushed = forge_git::run_in(
            "git",
            &["ls-remote", origin.to_str().unwrap(), "trunk"],
            repo.to_str(),
        );
        assert!(
            trunk_pushed.exit_ok && trunk_pushed.stdout.trim().is_empty(),
            "naming a branch must push that branch and nothing else"
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&origin);
    }

    /// The branch argument is not free-form text on its way to a shell — it
    /// lands in `git push`'s refspec position, where `:refs/heads/x` means
    /// *delete* `x` on the remote and git exits 0 having done it. `backup`
    /// existing to save a branch, the one thing it must never be able to do
    /// is destroy one and call that a push.
    #[test]
    fn backup_refuses_a_refspec_argument_rather_than_deleting_the_remote_branch() {
        let _guard = lock_cwd();
        let (repo, origin) = repo_with_named_trunk("forgectl-backup-refspec-test", "trunk");
        sh(
            &repo,
            "git branch precious && git push -q origin trunk precious",
        );
        let db = db_with_configured_trunk("trunk");

        let report = in_dir(&repo, || {
            backup(&db, Some(":refs/heads/precious".to_string()))
        });

        assert_eq!(report.exit_code(), 1, "a deletion must not report success");
        assert_eq!(
            report.message(),
            "':refs/heads/precious' is not a valid git branch name — nothing was pushed"
        );
        let survived = forge_git::run_in(
            "git",
            &["ls-remote", origin.to_str().unwrap(), "precious"],
            repo.to_str(),
        );
        assert!(
            survived.exit_ok && !survived.stdout.trim().is_empty(),
            "origin/precious was deleted by a command whose job is backing it up"
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&origin);
    }

    /// No `origin` is a failure of this command specifically: pushing is the
    /// whole of its job, so there is nothing left for it to have done. That is
    /// a different verdict from `merge-feature`'s over the same outcome, which
    /// is why the shared push path reports the outcome and lets each caller
    /// decide.
    #[test]
    fn backup_with_no_origin_says_so_plainly_and_fails() {
        let _guard = lock_cwd();
        let repo = init_repo("forgectl-backup-noorigin-test");
        let db = Database::new();

        let report = in_dir(&repo, || backup(&db, None));

        assert_eq!(report.exit_code(), 1);
        assert_eq!(
            report.message(),
            "no 'origin' remote configured — nothing to push main to"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Criterion 4: git's own words, not "push failed". Anything less leaves
    /// the operator re-running git by hand just to learn why.
    #[test]
    fn backup_surfaces_gits_own_error_text_when_the_push_fails() {
        let _guard = lock_cwd();
        let repo = init_repo("forgectl-backup-pushfail-test");
        sh(
            &repo,
            "git remote add origin /nonexistent/does-not-exist.git",
        );
        let db = Database::new();

        let report = in_dir(&repo, || backup(&db, None));

        assert_eq!(report.exit_code(), 1);
        let message = report.message();
        assert!(
            message.starts_with("push of main to origin failed: "),
            "unexpected message: {}",
            message
        );
        assert!(
            message.contains("/nonexistent/does-not-exist.git"),
            "git names the remote it could not reach; that text must survive: {}",
            message
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// `--max 0` is the daemon, and the supervisor's default vendor. A refusal
    /// it can wait out — a dirty trunk somebody is about to capture — must not
    /// end it: exiting 6 there took the supervisor's whole restart budget with
    /// it and reported a self-healing condition as a crash a minute later.
    #[test]
    fn an_unbounded_auto_loop_waits_out_a_refusal_that_a_bounded_one_reports() {
        assert!(
            !auto_loop_stops_here(0, CommandOutcome::refused()),
            "the daemon has to still be there when the trunk is cleaned"
        );
        assert!(
            auto_loop_stops_here(1, CommandOutcome::refused()),
            "a bounded run was asked for N ticks and has nothing left to do"
        );
        assert!(
            !auto_loop_stops_here(5, CommandOutcome::ok()),
            "a tick that worked never stops the loop"
        );
        // A failing gate on one feature says nothing about the next tick. The
        // fold still carries it out to the exit status.
        assert!(!auto_loop_stops_here(5, CommandOutcome::failed()));
        assert!(!auto_loop_stops_here(0, CommandOutcome::failed()));
    }
}
