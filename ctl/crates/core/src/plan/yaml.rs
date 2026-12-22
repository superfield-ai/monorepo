//! The one place plan files are turned into text and back.
//!
//! Everything the store writes goes through [`emit`] and everything it reads
//! goes through [`parse`], so the on-disk shape of the ledger is decided by
//! exactly two functions and one options constructor. That matters more here
//! than it usually would: these files are the ledger, they are reviewed in
//! `git diff`, and they are hand-edited. A silent change in the emitter's
//! defaults would re-render all 62 of them at once and bury a real change in
//! the noise, so [`serializer_options`] is pinned field by field and
//! [`serializer_options_are_pinned`] fails if upstream moves any of them.
//!
//! Two rules shape the output, and they pull against each other:
//!
//! 1. **Every string scalar is quoted.** A plan file is full of values a YAML
//!    reader would otherwise retype for us — `no` and `on` become booleans,
//!    `007` and `1.10` become numbers, an empty value becomes null. Quoting
//!    all of them removes the whole class.
//! 2. **Prose reads as prose.** A multi-line problem statement rendered as
//!    `"line1\nline2"` is not reviewable.
//!
//! serde-saphyr cannot do both automatically: `quote_all` and auto-selected
//! block scalars are mutually exclusive by construction (`ser/serializer.rs`
//! skips block styles entirely when `quote_all` is on). So rule 1 is the
//! global setting and rule 2 is opt-in per field, via [`prose`], which wraps
//! the value in `LitString` — the one path that forces literal block style
//! regardless of `quote_all` — and only when the value actually contains a
//! newline. A one-line acceptance criterion stays a one-line quoted scalar.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Serialize, Serializer};
use serde_saphyr::{Options, SerializerOptions};

/// The serializer settings every plan file is rendered with.
///
/// Constructed through `ser_options!` rather than a struct literal because
/// `SerializerOptions` is `#[non_exhaustive]`: the macro starts from
/// `Default::default()` and applies the overrides, which is the only way to
/// build one from outside the crate and the form upstream documents as stable.
///
/// The two that are load-bearing rather than cosmetic:
///
/// - `prefer_block_scalars: false`. At the upstream default of `true`, any
///   single-line string over 80 characters auto-converts to a folded `>-`
///   block re-wrapped at 80 columns — 246 of this repo's 1,340 live strings.
///   A one-word edit then re-flows every following line, which is the opposite
///   of a reviewable diff, and a folded block is the one style a human editor
///   silently breaks by over-indenting a continuation line.
/// - `yaml_12: false`. Turning it on adopts YAML 1.2 rules, under which
///   `yes`/`no`/`on`/`off`/`y`/`n` are no longer boolean spellings and so no
///   longer need quoting — which defeats half the point of `quote_all`.
///
/// `min_fold_chars`, `folded_wrap_chars` and `comment_position` are left at
/// their defaults and pinned anyway: the first two only gate `FoldStr`, which
/// this module never emits, and the third only affects `Commented`, which it
/// never emits either. Pinning them costs nothing and makes the test a
/// complete statement of the format.
pub fn serializer_options() -> SerializerOptions {
    serde_saphyr::ser_options! {
        quote_all: true,
        prefer_block_scalars: false,
        empty_as_braces: true,
        compact_list_indent: true,
        tagged_enums: false,
        anchor_generator: None,
        indent_step: 2,
        yaml_12: false,
    }
}

/// The reader settings every plan file is parsed with.
///
/// Deliberately stricter than the defaults, because these files are
/// hand-edited and a plan file that means something other than what its author
/// read is worse than one that refuses to load:
///
/// - duplicate keys are an error (already the upstream default; pinned here so
///   it stays one),
/// - merge keys (`<<`) are an error rather than being expanded — nothing this
///   module writes uses them, so one in a file is a mistake, and expanding it
///   silently would let a value come from somewhere the reader cannot see,
/// - alias replay is bounded well below the upstream defaults, since the
///   writer emits no anchors at all (`anchor_generator: None` and no wrapper
///   that would introduce one), so any alias here is hand-written,
/// - `strict_booleans` accepts only `true`/`false` as booleans, matching the
///   writer, which never emits a YAML 1.1 spelling.
///
/// `with_snippet` stays at its default `true`: it is what produces the caret
/// diagram that [`parse`] passes through untouched.
pub fn reader_options() -> Options {
    serde_saphyr::options! {
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::Error,
        merge_keys: serde_saphyr::MergeKeyPolicy::Error,
        alias_limits: serde_saphyr::alias_limits! {
            max_total_replayed_events: 1_024,
            max_replay_stack_depth: 8,
            max_alias_expansions_per_anchor: 16,
        },
        strict_booleans: true,
    }
}

/// Render one plan file, and verify it by reading it back before returning it.
///
/// The read-back is not a debug assertion — it runs on every file on every
/// write. It costs roughly 0.6 ms for the whole store and it is the only thing
/// standing between an emitter bug and a silently mangled ledger. When it
/// fails, the caller gets an `Err` and nothing has been written yet, because
/// the whole store is rendered before any file is touched.
///
/// `T: PartialEq` is what makes the check meaningful; `T: DeserializeOwned` is
/// what makes it possible. Both are cheap to satisfy — every plan-file type is
/// a plain derived struct.
pub fn emit<T>(value: &T) -> Result<String, String>
where
    T: Serialize + DeserializeOwned + PartialEq,
{
    let text = serde_saphyr::to_string_with_options(value, serializer_options())
        .map_err(|e| format!("could not render YAML: {}", e))?;
    let read_back: T = parse(&text).map_err(|e| {
        format!(
            "rendered YAML does not parse back — refusing to write it.\n{}",
            e
        )
    })?;
    if &read_back != value {
        return Err(
            "rendered YAML parses back to a different value — refusing to write it. \
             This is an emitter bug, not a bad input; the rendered text was:\n"
                .to_string()
                + &text,
        );
    }
    Ok(text)
}

/// Parse one plan file.
///
/// serde-saphyr's `Error` renders an annotate-snippets caret diagram naming
/// the line, the column and the offending token. That diagram is the whole
/// value of hand-editable files, so it is surfaced **verbatim** — do not wrap
/// it in a `format!("YAML parse error: {e}")` the way `crates/flow/src/parse.rs`
/// does, which collapses it onto one line. Callers that know the file name add
/// it as a line of their own above this string.
pub fn parse<T>(text: &str) -> Result<T, String>
where
    T: DeserializeOwned,
{
    serde_saphyr::from_str_with_options(text, reader_options()).map_err(|e| e.to_string())
}

/// The reader settings for a *version probe*, and nothing else.
///
/// As permissive as this parser gets, which is the exact opposite of
/// [`reader_options`] and deliberately so. The strict options exist to protect
/// the meaning of a file this build is about to *use*; a probe is not using
/// the file, it is asking the one question that decides whether this build is
/// entitled to have an opinion about it at all — "which format version is
/// this?".
///
/// Probing with the strict options got that backwards. Merge keys, duplicate
/// keys, YAML 1.1 booleans and unbounded aliases are all things a v2 writer
/// may legitimately emit and this reader refuses, so a newer file using any of
/// them failed the probe, and a failed probe is reported as corruption at
/// *our* version — refusing the whole plan, every untouched entity in it
/// included. Establishing the version first is what lets such a file be
/// skipped as unreadable-newer, which is what criterion 7 asks for.
///
/// `with_snippet: false` because nothing surfaces this reader's errors: a
/// probe that fails is not a diagnostic, it is a shrug, and the diagnostic a
/// human sees always comes from the typed read that follows.
pub fn probe_options() -> Options {
    serde_saphyr::options! {
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::LastWins,
        with_snippet: false,
    }
}

/// Parse with [`probe_options`]. Only for the version probe — everything this
/// module hands to the rest of the store goes through [`parse`].
pub fn parse_leniently<T>(text: &str) -> Result<T, String>
where
    T: DeserializeOwned,
{
    serde_saphyr::from_str_with_options(text, probe_options()).map_err(|e| e.to_string())
}

/// `serialize_with` for a prose field: a block scalar when the value has more
/// than one line, an ordinary quoted scalar when it does not.
///
/// `LitString` is the only wrapper that forces literal (`|`) block style with
/// no length gate — `FoldStr`'s `min_fold_chars` threshold does not apply to
/// it — so the choice made here is the choice that reaches the file. The
/// condition is what keeps a one-line acceptance criterion on one line instead
/// of turning it into a two-line `|-` block; an empty value takes the same
/// branch and emits `''`, never a block header with no body.
///
/// Values a literal block cannot hold — a carriage return, most notably — fall
/// back to a double-quoted scalar inside the serializer, which round-trips
/// them exactly. There is no post-emit clean-up pass over block bodies: one
/// was written, tested, and proven to corrupt a value whose interior line is
/// nothing but spaces. `git diff --check` noise from indent-only lines is
/// handled instead by the plan repo's local `core.whitespace -blank-at-eol`.
pub fn prose<S>(value: &str, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    if value.contains('\n') {
        serde_saphyr::LitString(value.to_string()).serialize(serializer)
    } else {
        // `quote_all` makes this a quoted scalar, never a bare one.
        serializer.serialize_str(value)
    }
}

/// `serialize_with` for a list of prose values — `acceptance_criteria` and
/// `test_plan` — applying [`prose`] element by element.
pub fn prose_list<S>(values: &[String], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    use serde::ser::SerializeSeq;
    let mut seq = serializer.serialize_seq(Some(values.len()))?;
    for value in values {
        // A newtype over `&str` is the only way to route an element through
        // `prose`: `serialize_with` applies to the field, not to its items.
        seq.serialize_element(&Prose(value))?;
    }
    seq.end()
}

/// The element adapter [`prose_list`] serialises through. Private: the two
/// public helpers are the whole interface.
struct Prose<'a>(&'a str);

impl Serialize for Prose<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        prose(self.0, serializer)
    }
}

// --- Tests ---

#[cfg(test)]
mod tests {
    include!("tests/yaml.rs");
}
use crate::db::Database;
use crate::plan::sidecar::StoreState;
use crate::plan::{git, lock, merge_driver, paths, schema, sidecar};
// --- Load ---

/// Whether a save happened, and — when it did not — whether running the same
/// command again would make it happen.
///
/// This exists so a *caller* can tell the difference, which before it existed
/// nobody could: every failure `save` has ever had went out as one
/// `Err(String)` that `forgectl` printed to stderr before exiting 0. A refused
/// mutation and an applied one were the same event to the plugin's
/// `/forgectl:*` commands, to `workctl`'s six subprocess hand-offs and to the
/// supervisor's restart logic, and the mutation itself existed only in the
/// memory of a process that was about to exit. The distinction is carried here
/// rather than in the error type because `Database::save`'s signature is fixed
/// — the design's MUST NOT list pins it, and widening it would spread a
/// `Result<(), SaveError>` across six subprocess boundaries and ~30 fixtures
/// for a fact two of them need.
///
/// The line between the two arms is not "how bad is it", it is **"is the
/// store's own state the reason"**:
///
/// - [`Refused`](Self::Refused) — another writer got to these entities first,
///   another writer still had the store's write lock when this save's wait ran
///   out, the plan branch moved under a path this save was writing, this save
///   was still rebuilding its commit when it ran out of attempts, or the
///   checkout was restored underneath us. Nothing is wrong with the store,
///   nothing was written over, and the same command run again reads the newer
///   state and applies cleanly. Every message on this path ends by saying so
///   out loud.
/// - [`Failed`](Self::Failed) — the store is at a format this build must not
///   write, its path is occupied by something that is not a plan, `local.json`
///   will not parse, the repository will not write an object or a tree, the
///   disk said no. Re-running changes nothing until a human does something
///   first.
///
/// Contention on the branch tip belongs on the **first** list and used to be
/// on the second, which was not a naming quibble: 23 saves in 2,841 exhausted
/// their rebuilds and reported a code documented as "re-running the command
/// changes nothing", so a caller obeying that documentation did not retry and
/// the mutation was gone. If a re-run is the remedy, the code has to say so.
///
/// Defaults to [`Saved`](Self::Saved) so that a database nobody has saved yet
/// does not read as a failure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SaveOutcome {
    /// The last save wrote everything it was asked to.
    #[default]
    Saved,
    /// The last save did not apply, and re-running the command is the fix.
    Refused,
    /// The last save did not apply, and re-running it will not help.
    Failed,
}

/// Exit code for a mutation that was **refused**: another writer got to those
/// entities first, another writer still held the store's write lock when this
/// one stopped waiting for it, or the plan checkout was restored underneath
/// the command. Nothing is wrong with the store, nothing was written over, and
/// running the same command again is the whole fix.
///
/// **Why 4 and 5, and not 1.** The codes `forgectl` already uses mean specific
/// things and none of them is free. `1` is `tree-status`'s *dirty trunk* —
/// `plugins/forgectl/scripts/trunk-clean-check.sh` matches it exactly
/// and blocks the session on it — as well as the import and load failures.
/// `2` is unparseable arguments or configuration. `3` is a flowd gate refusal,
/// which the workflow skill documents by number. `128` is `tree-status`'s "the
/// question does not apply here". Folding a save failure into `1` would make
/// "the plan did not save" indistinguishable from "trunk has uncommitted
/// work", which is the kind of collision that turns an exit code back into no
/// information at all.
///
/// They live in `forge-core` rather than in either binary because `forgectl` and
/// `workctl` both have to mean the same thing by them: the two hand each other
/// `--db` across six subprocess boundaries, and a caller that learned to retry
/// on 4 from one of them must not get "capability refused" from the other.
pub const EXIT_SAVE_REFUSED: i32 = 4;

/// Exit code for a mutation that **failed**: the store is at a plan format
/// this build must not write, its path is occupied by something that is not a
/// plan, `local.json` will not parse, the plan repository will not write an
/// object, a tree or its own index, the store's write lock cannot be opened or
/// locked at all, or the disk said no. Re-running the
/// command changes nothing until a human does something first. See
/// [`EXIT_SAVE_REFUSED`] for why these two numbers.
///
/// Nothing about *contention* reaches this code. A branch tip that moved, a
/// rebuild budget spent riding out other people's commits, a path another
/// process took between the check and the `rename` — every one of those is a
/// race that a second attempt settles, and every one of them is
/// [`EXIT_SAVE_REFUSED`].
pub const EXIT_SAVE_FAILED: i32 = 5;

impl SaveOutcome {
    /// The exit code a command owes after [`save`] handed it an error.
    ///
    /// Asked only on the failing path, so [`Saved`](Self::Saved) cannot reach
    /// it — and it answers for that case with the failure code rather than
    /// with `0`, deliberately. This function has exactly one thing it must
    /// never do, which is report a lost mutation as a success; making that
    /// unreachable by construction is better than making it a branch somebody
    /// can get wrong later.
    pub fn failure_exit_code(self) -> i32 {
        match self {
            SaveOutcome::Refused => EXIT_SAVE_REFUSED,
            SaveOutcome::Saved | SaveOutcome::Failed => EXIT_SAVE_FAILED,
        }
    }
}

/// One reason a save did not complete, and what a caller should do about it.
///
/// Private, and it stays private: it is the internal spelling that lets the
/// dispositions above survive the walk back up to [`save`], which flattens it
/// into the `Result<(), String>` the public API is pinned to.
#[derive(Debug)]
pub(super) struct Failure {
    pub(super) outcome: SaveOutcome,
    pub(super) message: String,
    /// The paths another forgectl or workctl process was demonstrably writing
    /// at the moment this save stopped.
    ///
    /// Empty for every failure that is nobody's fault but ours — a full disk,
    /// a repository we cannot write, a store at a format we must not touch.
    /// Non-empty only where the *evidence* of a contender is in hand: a path
    /// that changed between the conflict check and the `rename` a microsecond
    /// later, or one the plan branch gained a new blob for while we were
    /// building our commit. [`reconcile`] uses it for one decision and one
    /// only — whether undoing our own write to that entity would be undoing
    /// somebody else's — because with two saves projecting *identical* bytes
    /// there is nothing in the file itself that tells the two apart. See
    /// [`reconcile`]'s third arm.
    pub(super) contended: Vec<PathBuf>,
}

impl Failure {
    /// Somebody else got here first. Nothing is wrong; re-run the command.
    pub(super) fn refused(message: impl Into<String>) -> Self {
        Failure {
            outcome: SaveOutcome::Refused,
            message: message.into(),
            contended: Vec::new(),
        }
    }

    /// Somebody else got here first, and these are the paths they were on.
    /// Same disposition as [`refused`](Self::refused) — re-running is the
    /// whole fix — with the evidence attached.
    pub(super) fn contended(message: impl Into<String>, paths: Vec<PathBuf>) -> Self {
        Failure {
            outcome: SaveOutcome::Refused,
            message: message.into(),
            contended: paths,
        }
    }

    /// Something is wrong with the store, the disk or git. Re-running it will
    /// not help until that is dealt with.
    pub(super) fn failed(message: impl Into<String>) -> Self {
        Failure {
            outcome: SaveOutcome::Failed,
            message: message.into(),
            contended: Vec::new(),
        }
    }
}

/// The longest a commit subject may be. `git log --oneline` and every tool
/// that renders a subject truncate somewhere; 72 is where they agree.
pub(super) const SUBJECT_LIMIT: usize = 72;

/// The longest the argv echoed into a commit body may be.
///
/// A bound rather than a taste: the body is the value of a single `-m`
/// argument, and one `exec` argument over `MAX_ARG_STRLEN` — 128 KiB on Linux
/// — fails the whole `git commit` with `E2BIG`. 4 KiB is far under that and
/// far over any command a human types, so the cap is invisible in practice and
/// the failure it prevents is total. See [`body_of`].
pub(super) const BODY_LIMIT: usize = 4_096;

/// The flag every forgectl process uses to hand the store to the next one, and
/// the one thing a commit subject is better off not repeating. See
/// [`subject_of`].
pub(super) const STORE_FLAG: &str = "--db";

/// Write a whole plan store.
///
/// `Database::save` is a delegation to this, and the shape of it is the one
/// idea the whole feature turns on: **nothing here consults a dirty flag to
/// decide what to write.** The database is *projected* onto the exact bytes
/// every plan file ought to hold, and that projection is diffed against the
/// baseline the load captured. Derived state — branch shas, CI counts, review
/// verdicts, claims — is missing from the projection because it is missing
/// from the file types, so the seven sync arms and the two claim arms
/// mechanically produce an empty change set, and an empty change set never
/// reaches git at all. The alternative, auditing forty command arms for
/// whether they set `dirty` honestly, would put the highest-risk regression in
/// this feature behind human vigilance; a projection cannot be wrong that way.
///
/// The order is forced, and each step earns its place:
///
/// 0. **take the store's write lock**, and hold it across every step below.
///    It is taken here rather than deeper down because the step that has to be
///    covered is step 5: an empty change set returns before the conflict scan
///    ever runs, and that is the path every sync, every claim and every CI
///    record takes. It is taken here rather than higher up — around a command,
///    or from load to save — because `forgectl shell` and `workctl loop` hold a
///    database open for minutes while spawning `forgectl` children against the
///    same store, so a lock that spanned a load would be a parent waiting on
///    its own child. See [`lock`].
/// 1. **bootstrap** when the store is not a live plan checkout. A *mutating*
///    command is the first thing that may create a plan repository; reads
///    never do. A bootstrap that turns out to have merely re-attached a
///    checkout to an existing branch stops the save dead — see below.
/// 2. **refuse a poisoned store.** Reading a file from a newer forgectl is
///    fine and required. Writing it back at our version would silently drop
///    whatever we could not parse, so a store holding one is readable and not
///    writable.
/// 3. **project**, which includes deciding which entities are complete, where
///    they go, and what date they carry.
/// 4. **diff**, and re-read from disk every file we mean to touch. That
///    re-read is the per-entity replacement for the old whole-file
///    `(mtime, length)` stamp, and it is finer: another process rewriting
///    feature X does not stop us saving our change to feature Y. The same
///    pass records what each path held, because that is what an undo has to
///    put back.
/// 5. **short-circuit an empty change set** — after the sidecars, which is
///    where a sync's work actually goes — with no git subprocess of any kind.
///    That path never reaches step 4, so its concurrency guard is
///    [`sidecar::write`]'s own: both sidecars are merged entry by entry
///    against what is on disk instead of being rewritten from this process's
///    snapshot of them.
/// 6. **set aside every entity another process has moved underneath us**, and
///    save the rest. A refusal is per entity, not per save: the contested
///    file is left exactly as it is and named in the error, and the entities
///    that were never in dispute are written and committed. That is what
///    stops one contested feature from wedging a long-running process — the
///    rejected mutation stays in the database and would otherwise be in every
///    projection it ever makes again, so an all-or-nothing refusal turns into
///    a permanent one, for entities the user never touched. The one exception
///    is an entity bound by [`StoreState::bound`]: if any of those is
///    contested the whole save is refused, no file and no sidecar written.
///    While a bound set is pending, step 7 also writes the sidecars *after*
///    the commit, so no cache records what the branch does not hold.
/// 7. **write, stage, commit once**, adopting each path into the baseline as
///    it lands so our own write is not a conflict for our next save — and if
///    anything from the write onwards fails, put back exactly what this save
///    touched, baseline included.
pub fn save(store: &Path, db: &Database, state: &mut StoreState) -> Result<(), String> {
    let outcome = match paths::decline_before_locking(store) {
        // A path forgectl will not manage gets no lock file beside it. See
        // [`decline_before_locking`].
        Err(message) => Err(Failure::failed(message)),
        Ok(()) => match lock::hold(store) {
            // Held across the whole of `attempt` and dropped the moment it
            // returns, so a save queues behind a save and nothing queues
            // behind a *load*. See [`lock`] for why the guard is neither wider
            // than this nor narrower: narrower — inside `write_and_commit` —
            // would miss the empty-change-set return below, which is the path
            // every sync, claim and CI record takes and the one that
            // measurably loses writes.
            Ok(guard) => {
                let outcome = attempt(store, db, state);
                drop(guard);
                outcome
            }
            // Waiting out the bound for another writer is a race lost, not a
            // store broken: the same command run again is the whole fix, and
            // it gets the exit code that says so.
            Err(lock::Refusal::Busy(message)) => Err(Failure::refused(message)),
            Err(lock::Refusal::Broken(message)) => Err(Failure::failed(message)),
        },
    };
    // Recorded on every path, the successful one included, so that
    // `last_save` is always about the save that just ran. See [`SaveOutcome`].
    state.last_save = match &outcome {
        Ok(()) => SaveOutcome::Saved,
        Err(failure) => failure.outcome,
    };
    outcome.map_err(|failure| failure.message)
}

/// [`save`] itself, with the disposition of each failure still attached.
///
/// Every `return Err` below says which of the two kinds it is, out loud, at
/// the point where the reason is known — which is the only place it can be
/// decided honestly. Reconstructing it afterwards by matching on the message
/// text would put a second copy of the policy in a regex, and the messages are
/// written for humans and change when a human is confused by one.
fn attempt(store: &Path, db: &Database, state: &mut StoreState) -> Result<(), Failure> {
    if !paths::is_live_checkout(store)
        && paths::bootstrap(store).map_err(Failure::failed)? == paths::Bootstrapped::Reattached
    {
        // The checkout was missing, so the `load` that produced `db` read an
        // empty store — but the branch was there the whole time and has just
        // been checked out again, so the store now holds every entity that
        // load could not see. Projecting `db` over that would write an empty
        // `plan.yaml` across the real one and leave the whole ledger as
        // untracked-but-unknown files that the *next* save would then diff
        // against and delete. There is no honest merge to do here and nothing
        // has been lost, so stop: the re-run reads the restored store and does
        // exactly what was asked.
        // Refused, not failed: nothing is wrong with the store — the ledger
        // is intact and now visible again — and the re-run this message asks
        // for is all it takes.
        return Err(Failure::refused(format!(
            "the plan checkout at {} was missing and has been restored from {}. \
             This command's plan was loaded before that, so it does not know what \
             the restored store holds and saving it would write over the ledger. \
             Nothing has been changed — re-run this command.",
            store.display(),
            paths::bare_dir(store).display()
        )));
    }

    // Best-effort and silent on failure: a node whose local git config could
    // not be written for some reason still gets the rest of this save, and
    // the next mutating command tries again. Run unconditionally, on the
    // already-a-checkout path as much as the just-bootstrapped one, so a
    // store created by a build that predates this feature — or a config a
    // human wiped by hand — self-heals on the next write rather than staying
    // silently unconfigured until somebody notices a sync did nothing.
    let _ = merge_driver::configure(&paths::bare_dir(store), &merge_driver::this_forgectl_exe());

    // The message already names the file and both versions, and says what to
    // do about it; a save has nothing to add to it. Failed rather than
    // refused: re-running against a store this build must not write does the
    // same nothing again, and the remedy in the message is to upgrade.
    if let Some(poison) = &state.poison {
        return Err(Failure::failed(poison.clone()));
    }

    let completed = schema::completion_dates(store, db, state);
    let desired = schema::render(db, &completed, &state.dormant).map_err(Failure::failed)?;
    let change = Changes::between(&state.baseline, &desired);

    // Everything past this line is the part a sync must never reach — and
    // note that the sidecars are still written on the way out of it. A sync's
    // whole product is derived state, and it has to land durably even
    // though — because — none of it belongs in a commit. The concurrency
    // guard for this path is inside that write, per entry, because the one
    // below is on the other side of the return.
    if change.is_empty() {
        state.completed = completed;
        // Nothing to commit, so every record on its way into the plan is in it.
        state.sidecars.moving = false;
        sidecar::write(store, db, &mut state.sidecars).map_err(Failure::failed)?;
        state.bound.clear();
        return Ok(());
    }

    // One read of every touched path, answering both of the questions the
    // rest of this function has about it: has somebody else moved it since we
    // loaded, and what is in it right now.
    let mut before = Inspection::of(&change, store, &state.baseline);
    // A bound entity this save did not change is still part of the set that
    // lands together: an audit edited meanwhile refuses the save too.
    before.recheck_bound(store, &state.baseline, &state.bound);
    // A noted commit names one caller's whole change, so half of it must not land under that name.
    // Nor half of a move out of `local.json`, which is cleared after this.
    let whole = state.note.is_some() || state.sidecars.moving;
    if (whole && !before.contested.is_empty()) || before.contests_any(&state.bound) {
        // Before any file and any sidecar: what depends on a bound entity, an
        // archive move or a cached merge commit, must not land without it.
        // The binding stays, so a retry of this same in-memory change is
        // refused again. A session that must go on instead asks
        // `Database::take_refused_binding` and reloads
        // (`forgectl-plan-save-sidecars-recoverable`).
        state.bound_refused = true;
        return Err(Failure::refused(before.refusal(false)));
    }
    let change = change.minus_contested(&before);

    if change.is_empty() {
        // Every path this save meant to touch is contested, so there is
        // nothing to write and nothing to undo.
        return Err(Failure::refused(before.refusal(false)));
    }

    // A test-only stop, so that a regression test can put a real concurrent
    // writer exactly here — between the conflict check and the write it is
    // supposed to protect. Nothing in a release build reads this.
    git::pause_for_tests(git::PAUSE_BEFORE_WRITING);

    // What actually reached the disk, filled in as it lands. A save that
    // stops half way through is entitled to undo *this* and nothing else —
    // the file it never got to is not its to put back, however sure it is
    // about what used to be in it. See [`reconcile`].
    let mut published = Published {
        note: state.note.clone(),
        ..Published::default()
    };
    if !state.bound.is_empty() {
        // What the held-back sidecar write will need if it dies after the plan
        // commit: the next load restores it from this record.
        super::repair::record_repair(store, db, &state.bound).map_err(Failure::failed)?;
    }
    if let Err(failure) =
        write_and_commit(store, db, &change, &desired, &before, state, &mut published)
    {
        super::repair::discard_repair(store);
        return Err(git::reconcile(
            store, &published, &desired, &before, state, failure,
        ));
    }

    // Said once: the next save of this database is another change.
    state.note = None;

    // Pin what this save filed things under, so that the *next* save of this
    // same database resolves the same dates rather than re-running a ladder
    // whose lower rungs have moved underneath it. Committing here changes the
    // plan repository's own HEAD date, which is one of those rungs.
    state.completed = completed;

    // The node-local copies of the records this commit took into the plan.
    // A write that fails leaves them beside the shared ones, and the next
    // load finds that they are already in.
    if std::mem::take(&mut state.sidecars.moving) && state.bound.is_empty() {
        let cleared =
            injected_sidecar_fault().and_then(|()| sidecar::write(store, db, &mut state.sidecars));
        if let Err(message) = cleared {
            eprintln!("forgectl: {message}. The plan commit landed; the next save clears the node-local queue and batch records.");
            state.sidecars.moving = true;
        }
    }

    // The sidecars [`write_and_commit`] held back for a bound set. No undo
    // from here: the commit has landed.
    if !state.bound.is_empty() {
        // The commit has landed, so the binding is spent whatever the write
        // does. A failed write leaves the repair record for the next load.
        state.bound.clear();
        let written =
            injected_sidecar_fault().and_then(|()| sidecar::write(store, db, &mut state.sidecars));
        if let Err(message) = written {
            return Err(Failure::failed(format!(
                "{message}. The plan commit landed; the next forgectl command restores \
                 the sidecar entries from it."
            )));
        }
        super::repair::discard_repair(store);
    }

    if before.contested.is_empty() {
        return Ok(());
    }
    // The uncontested entities are saved and committed; the caller still has
    // to hear that the rest was not, because the mutation it asked for is
    // still only in memory.
    Err(Failure::refused(before.refusal(true)))
}

/// A debug-build fault: fail the sidecar write that follows a bound save's plan
/// commit, so a test can prove the next command repairs it. A release build
/// has no such variable.
#[cfg(debug_assertions)]
fn injected_sidecar_fault() -> Result<(), String> {
    match std::env::var_os("FORGECTL_TEST_FAIL_SIDECAR_AFTER_COMMIT") {
        Some(_) => Err("injected fault: the sidecar write failed after the plan commit".into()),
        None => Ok(()),
    }
}

#[cfg(not(debug_assertions))]
fn injected_sidecar_fault() -> Result<(), String> {
    Ok(())
}

/// Everything a save does once it has decided what to write: the projection
/// onto disk, the node-local sidecars, and one commit.
///
/// Split out of [`save`] for one reason — so that there is exactly one place
/// to hang the rollback on. A write that dies half way through the set, a
/// sidecar the disk refused, a ref lock held by a git process that has
/// stopped, a repository whose objects we cannot write: they leave the same
/// mess and they all want the same undo.
///
/// The failure that used to dominate this path was `git add` losing the race
/// for the checkout's `index.lock`, which two forgectl processes committing at
/// once produced as a matter of course, since git does not wait for that lock
/// — it exits 128. That one is gone: a save stages into an index of its own
/// (see [`TemporaryIndex`]) and rebuilds its commit when the branch moves, so
/// concurrency now delays a save rather than failing it.
///
/// With a bound set pending the sidecars are left to the caller, which writes
/// them once the commit has landed.
///
/// The order — disk, then sidecars, then the branch — is not an accident of
/// how it was written, and it is worth stating because the obvious
/// alternative is defensible right up until you count the windows. Publishing
/// the commit *first* and then materialising the checkout from it would leave
/// two states nothing recovers from: a process killed in between leaves a
/// checkout that reads as the old value while the branch holds the new one,
/// and every later load believes the checkout — and, worse, any concurrent
/// save whose conflict check runs inside that same gap sees a file that still
/// matches its baseline and concludes, correctly by every test available to
/// it, that nobody has touched the entity. Writing the disk first inverts
/// both: the checkout is never *behind* the branch for a path this save
/// touched, so a crash costs a commit rather than a mutation, and a
/// contender's very first read tells it the truth.
pub(super) fn write_and_commit(
    store: &Path,
    db: &Database,
    change: &Changes,
    desired: &BTreeMap<PathBuf, String>,
    before: &Inspection,
    state: &mut StoreState,
    published: &mut Published,
) -> Result<(), Failure> {
    // The one step that can refuse rather than fail is the projection: its
    // last act before each `rename` is to re-ask the question the inspection
    // asked, and somebody else having answered it differently in the meantime
    // is not a broken store. Everything after it — the sidecars, git — fails.
    change.apply(store, desired, before, state, published)?;
    if state.bound.is_empty() {
        sidecar::write(store, db, &mut state.sidecars).map_err(Failure::failed)?;
    }
    // A test-only stop between the write and the commit, so that a test can
    // put another process's *commit* of the same entity exactly here.
    git::pause_for_tests(git::PAUSE_BEFORE_COMMITTING);
    git::commit(
        store,
        published,
        desired,
        before,
        &crate::node::Signer::for_config(db.config()),
    )
}

/// Exactly what this save put into the checkout, and the git object for each
/// of it.
///
/// Two jobs, and they are the two halves of what went wrong before it
/// existed.
///
/// It is the **content of the commit**. The blob for every written path is
/// hashed out of the temporary this save wrote and nobody else can name, so
/// what gets committed is what the projection said, full stop. Staging from
/// the working tree instead — `git add -A -- <path>`, which is how this
/// started — makes the commit's content whatever happens to be on disk at the
/// instant `git add` runs, so every race in a shared checkout became a race
/// in the published history: a loser's commit carrying the winner's bytes
/// under the loser's subject, and a winner's `git add` dying outright with
/// "pathspec did not match any files" because somebody's undo had deleted the
/// file between its write and its stage.
///
/// It is also the **extent of the undo**. `Changes` says what a save intended;
/// this says what it actually did, and only what it actually did may be put
/// back. A rollback driven from the intention reverted files this save had
/// been refused before it ever wrote them — which, when two saves project
/// identical bytes, is precisely the winner's file.
#[derive(Debug, Default)]
pub(super) struct Published {
    /// Store-relative path and the blob id of the bytes this save published
    /// there, in the order they landed.
    pub(super) writes: Vec<(PathBuf, String)>,
    /// Store-relative paths this save removed from the checkout.
    pub(super) deletes: Vec<PathBuf>,
    /// What the caller asked this commit to say about itself.
    pub(super) note: Option<super::note::CommitNote>,
}

impl Published {
    /// Every path this save actually touched, writes first, in a stable
    /// order.
    pub(super) fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.writes
            .iter()
            .map(|(path, _)| path)
            .chain(self.deletes.iter())
    }
}

/// The paths one save intends to touch, and nothing about their contents.
///
/// Split into writes and deletes because git and the rollback treat them
/// differently, and kept as paths rather than as a copy of the bytes because
/// the bytes are already in the projection the caller is holding.
pub(super) struct Changes {
    /// Paths whose desired bytes differ from the baseline, plus the ones the
    /// baseline has never seen at all.
    writes: Vec<PathBuf>,
    /// Paths the baseline holds that the projection no longer wants. An
    /// archive move is one of these and one write, which is exactly what git
    /// records as a rename.
    deletes: Vec<PathBuf>,
}

impl Changes {
    pub(super) fn between(
        baseline: &BTreeMap<PathBuf, String>,
        desired: &BTreeMap<PathBuf, String>,
    ) -> Self {
        let writes = desired
            .iter()
            .filter(|(path, text)| baseline.get(*path) != Some(text))
            .map(|(path, _)| path.clone())
            .collect();
        let deletes = baseline
            .keys()
            .filter(|path| !desired.contains_key(*path))
            .cloned()
            .collect();
        Changes { writes, deletes }
    }

    fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.deletes.is_empty()
    }

    /// Every path this save means to write or delete, in a stable order.
    fn touched(&self) -> impl Iterator<Item = &PathBuf> {
        self.writes.iter().chain(self.deletes.iter())
    }

    /// This change set with every contested entity taken out of it.
    ///
    /// Taken out by *entity*, not by path, and the difference is a real one:
    /// archiving a feature is a write of `archive/<YYYY>/<MM>/features/x.yaml`
    /// and a delete of `features/x.yaml`. If the delete were contested and the
    /// write went ahead anyway, the same id would exist in both trees at once;
    /// the other way round it would exist in neither. Half a move is not a
    /// smaller move, it is a different and wrong one, so both halves stand or
    /// fall together.
    fn minus_contested(self, before: &Inspection) -> Changes {
        if before.contested.is_empty() {
            return self;
        }
        let contested: BTreeSet<(String, String)> = before
            .contested
            .keys()
            .map(|path| entity_of(path))
            .collect();
        let keep = |path: &PathBuf| !contested.contains(&entity_of(path));
        Changes {
            writes: self.writes.into_iter().filter(|p| keep(p)).collect(),
            deletes: self.deletes.into_iter().filter(|p| keep(p)).collect(),
        }
    }

    /// Put the projection on disk: every changed file written, every path the
    /// projection dropped removed — and the baseline moved onto each one as
    /// soon as it lands.
    ///
    /// The per-path adoption is not bookkeeping, it is the difference between
    /// a failure that costs one command and one that costs the rest of the
    /// process's life. `state.baseline` is what the *next* save compares disk
    /// against, so a baseline still holding the pre-write bytes of a file we
    /// have already written reads, on that next save, as "another forgectl
    /// process wrote this" — a refusal aimed at our own bytes, and one that
    /// can never clear, because nothing ever re-reads. Adopting the whole
    /// projection at the end instead, once everything downstream had also
    /// succeeded, is what used to leave that gap: `workctl loop` holds one
    /// Database across fifteen save points and swallows the error at every one
    /// of them, so a single failed commit silently dropped every plan mutation
    /// for the rest of the run.
    ///
    /// Adopting per path is only truthful because the undo puts both halves
    /// back together — see [`reconcile`], which restores the baseline entry
    /// for every path this save published as well as the file.
    pub(super) fn apply(
        &self,
        store: &Path,
        desired: &BTreeMap<PathBuf, String>,
        before: &Inspection,
        state: &mut StoreState,
        published: &mut Published,
    ) -> Result<(), Failure> {
        // Every temporary this save creates, published or not. Whatever is
        // still here at the end is one the publish never reached, and it is
        // ours to remove — a `rename` leaves nothing behind at the old name,
        // and the name carries this process's pid and a per-call counter (see
        // `temporary_for`), so nothing else can be under it.
        let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
        let outcome = self.publish(store, desired, before, state, published, &mut staged);
        for (_, temporary) in &staged {
            let _ = std::fs::remove_file(temporary);
        }
        outcome
    }

    /// [`apply`](Self::apply) itself, with the temporaries left for the caller
    /// to clean up on every path out.
    ///
    /// The three phases are ordered by what each one costs if it is wrong:
    ///
    /// 1. **Stage and hash, touching nothing anyone can see.** Every write
    ///    goes into a temporary beside its target and every temporary is
    ///    hashed into the object store in one `hash-object`. Doing the hashing
    ///    here — from a file only this process knows the name of — is what
    ///    makes the commit's content *this save's projection* rather than
    ///    whatever the checkout happens to hold when git is next asked. It is
    ///    also free: the bytes are already on the platter because they had to
    ///    be flushed anyway.
    /// 2. **Ask about every path before publishing any of them.** A save that
    ///    is going to be overtaken is overwhelmingly likely to find out here,
    ///    before it has written a single visible byte — which is the state
    ///    with nothing to undo, and therefore the state in which it cannot
    ///    undo somebody else's work by mistake. An archive move is the case
    ///    that makes this worth a whole extra pass: it is a write and a
    ///    delete, and the old order published the write and only then
    ///    discovered that the winner had already taken the delete.
    /// 3. **Publish**, re-asking the same question one syscall before each
    ///    `rename` and each `remove_file`, because phase 2 is a check-then-act
    ///    on its own.
    fn publish(
        &self,
        store: &Path,
        desired: &BTreeMap<PathBuf, String>,
        before: &Inspection,
        state: &mut StoreState,
        published: &mut Published,
        staged: &mut Vec<(PathBuf, PathBuf)>,
    ) -> Result<(), Failure> {
        for relative in &self.writes {
            let text = desired
                .get(relative)
                .expect("every write comes from the projection it is diffed against");
            let path = store.join(relative);
            // The temporary is written and flushed *first*, so that the only
            // thing left between the re-check below and the publish is the
            // `rename` itself. Staging after the re-check would put a file
            // creation, a write and an `fsync` — milliseconds — back inside
            // the window that check exists to close.
            let temporary = stage_atomically(&path, text).map_err(Failure::failed)?;
            staged.push((relative.clone(), temporary));
        }
        let blobs = hash_staged(store, staged).map_err(Failure::failed)?;

        for relative in self.touched() {
            let path = store.join(relative);
            still_as_inspected(&path, before.prior.get(relative))
                .map_err(|taken| Failure::contended(taken, vec![relative.clone()]))?;
        }

        for ((relative, temporary), blob) in staged.iter().zip(blobs) {
            let path = store.join(relative);
            still_as_inspected(&path, before.prior.get(relative))
                .map_err(|taken| Failure::contended(taken, vec![relative.clone()]))?;
            publish_staged(temporary, &path).map_err(Failure::failed)?;
            let text = desired
                .get(relative)
                .expect("every write comes from the projection it is diffed against");
            state.baseline.insert(relative.clone(), text.clone());
            published.writes.push((relative.clone(), blob));
        }
        for relative in &self.deletes {
            let path = store.join(relative);
            // The same question before a removal, and it matters more here
            // than on a write: a write that loses this race replaces bytes
            // that are still recoverable from the branch, and a delete that
            // loses it takes away a file whose *new* content nobody has seen
            // yet.
            still_as_inspected(&path, before.prior.get(relative))
                .map_err(|taken| Failure::contended(taken, vec![relative.clone()]))?;
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                // Somebody removing the file we were going to remove has
                // produced the state we wanted; that is not a failure.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(Failure::failed(format!(
                        "could not remove {}: {}",
                        path.display(),
                        e
                    )))
                }
            }
            state.baseline.remove(relative);
            published.deletes.push(relative.clone());
        }
        Ok(())
    }
}

/// The mode every plan file is committed with. They are ordinary, non-executable
/// text files and nothing in the store creates any other kind.
pub(super) const PLAN_FILE_MODE: &str = "100644";

/// Write each staged temporary into the plan repository's object store and
/// hand back its blob id, in the order they were staged.
///
/// One `hash-object` for the whole set, and it is deliberately the *temporary*
/// that is hashed rather than the published file: the temporary's name carries
/// this process's pid and a per-call counter, so no other writer can be inside
/// it, and hashing it before the `rename` puts the commit's content beyond the
/// reach of anything another process does to the checkout afterwards. That is
/// the whole point — the alternative, `git add` reading the working tree at
/// commit time, is what let a losing save commit the winner's bytes under its
/// own subject, and what made a winner's stage fail outright when a loser's
/// undo removed the file underneath it.
///
/// `--no-filters` because a blob must be exactly the bytes the projection
/// rendered. An `autocrlf` or a `text=auto` attribute inherited from a human's
/// configuration would otherwise be free to rewrite the ledger's line endings
/// on the way into git and back out again, which is a very quiet way to make
/// every plan file read as modified for ever.
///
/// Blobs written here for a save that then refuses are unreferenced objects,
/// which cost nothing and are collected in the ordinary way: nothing reads an
/// object no tree points at.
fn hash_staged(store: &Path, staged: &[(PathBuf, PathBuf)]) -> Result<Vec<String>, String> {
    if staged.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["hash-object", "-w", "--no-filters", "--"];
    let names: Vec<&str> = staged
        .iter()
        .map(|(_, temporary)| git::arg(temporary))
        .collect::<Result<_, _>>()?;
    args.extend(names);

    let written = git::output(store, &args)?;
    let blobs: Vec<String> = written
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if blobs.len() != staged.len() {
        return Err(format!(
            "git hash-object answered for {} of the {} files this save wrote, so the commit \
             it would build is not the change that was asked for. Nothing has been \
             committed. git said:\n{}",
            blobs.len(),
            staged.len(),
            written
        ));
    }
    if let Some(odd) = blobs
        .iter()
        .find(|blob| blob.is_empty() || !blob.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return Err(format!(
            "git hash-object answered with {odd:?}, which is not an object id, so this save \
             cannot tell what it would be committing. Nothing has been committed."
        ));
    }
    Ok(blobs)
}

/// The entity a store-relative path belongs to: the directory that says what
/// kind of thing it is, and the id in its file name.
///
/// `features/x.yaml` and `archive/2026/08/features/x.yaml` both answer
/// `("features", "x")`, which is the whole reason this exists — an archive
/// move is two paths for one entity, and [`Changes::minus_contested`] must not
/// take one of them without the other. `plan.yaml` answers `("", "plan")`,
/// which collides with nothing because no entity file lives at the root.
pub(super) fn entity_of(relative: &Path) -> (String, String) {
    let kind = relative
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let id = relative
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    (kind, id)
}

/// Why one path this save meant to touch has been left alone instead.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Contest {
    /// The baseline holds this file and what is on disk no longer matches it.
    /// Somebody wrote to it — or removed it — after we read it.
    Changed,
    /// The baseline never held this file and it is there anyway, so somebody
    /// created it after we read the store. Two processes reaching for the same
    /// new id is the ordinary way into this.
    Created,
}

/// What one pass over the touched paths found, just before the save writes.
///
/// Both of its jobs come out of the same `read_to_string`, which is why they
/// are one structure and one pass rather than two: the read is the expensive
/// part, and doing it twice would also open a window between the check and the
/// bytes it was supposed to be checking.
pub(super) struct Inspection {
    /// What each touched path held on disk before this save, `None` for one
    /// that was not there.
    ///
    /// This — not `HEAD`, not the projection — is what an undo puts back when
    /// the branch has not moved. See [`reconcile`] for why the distinction is
    /// worth a field.
    pub(super) prior: BTreeMap<PathBuf, Option<String>>,
    /// The paths another process has moved underneath us, and how. A
    /// `BTreeMap` so a refusal names them in a stable order.
    pub(super) contested: BTreeMap<PathBuf, Contest>,
    /// The blob the plan branch held for each touched path at the moment this
    /// save started, absent for a path the branch did not track.
    ///
    /// Read once here so that a rollback can answer one question it cannot
    /// answer any other way: *did the branch move under this path while we
    /// ran?* Comparing the branch against [`prior`](Self::prior) at rollback
    /// time does not answer it, because the two legitimately differ whenever a
    /// human has an uncommitted edit in the checkout — which is the entire
    /// reason `prior` exists. Only a before-and-after of the branch itself
    /// distinguishes "the branch always said something else" from "another
    /// forgectl process committed this path while we were working", and those
    /// two want opposite undos: the first wants `prior` back, the second must
    /// not have `prior` written over a commit that has already landed.
    ///
    /// One `ls-tree` for the whole change set, on the save path only — a
    /// change set that is empty (every sync, every claim) returns long before
    /// this runs, so no read-only invocation pays for it.
    pub(super) branch: BTreeMap<PathBuf, String>,
    /// The commit [`branch`](Self::branch) was read at, and the commit this
    /// save's own commit will name as its parent.
    ///
    /// Read here rather than at commit time so that the blobs and the tip
    /// cannot describe two different moments — a `ls-tree HEAD` straddling
    /// somebody else's `update-ref` would answer for a tree this save never
    /// compared against, which is the one thing the contention check must not
    /// be built on.
    pub(super) tip: Option<git::Tip>,
}

impl Inspection {
    /// Read every path `change` means to touch, and decide which of them
    /// another process has taken over.
    ///
    /// This is the *read-time* half of the concurrency story, and it is
    /// deliberately not a lock: [`lock`] is where waiting and its timeout
    /// live, and it excludes only the processes that ask — every build of
    /// `forgectl` and `workctl` carrying it, and nothing a human runs by hand.
    /// This scan is what those unexcluded writers meet. What is owed here is
    /// the guarantee the old `(mtime, length)` stamp gave — a save never
    /// silently discards a concurrent writer's work — and a per-file
    /// comparison against the bytes we read at load gives it at finer
    /// granularity, with no lock file, no new dependency and no git
    /// subprocess.
    ///
    /// On its own it is a check-then-act, and it was one for a while: this
    /// scan runs, and the write it protects happens milliseconds later, after
    /// a render, a diff and an `ls-tree`. A process writing in that gap was
    /// invisible, and three concurrent `forgectl set-handoff x` processes produced
    /// two clean successes, two commits and two different values for one
    /// field, with neither process told. [`still_as_inspected`] is the other
    /// half: the same question, re-asked with the temporary already on disk
    /// and one `rename` left to go. The module header sets out what the two of
    /// them together do and do not guarantee.
    ///
    /// A path the baseline never held is contested when the file is
    /// nevertheless there: "I did not read this and it already exists" is
    /// somebody else's creation, not a fresh one of ours. Without that arm,
    /// two processes adding the same feature id at the same time would both
    /// report success and the second would silently replace the first — which
    /// the whole-store stamp did catch, so leaving it out would have been a
    /// regression from the thing this replaced.
    ///
    /// It is skipped entirely for a database with an **empty** baseline, and
    /// that exception is load-bearing rather than convenient: an empty
    /// baseline means this database read nothing, so it has nothing to
    /// conflict with. `forgectl import` is the live case — it builds a plan from a
    /// JSON export and writes it over whatever is at the target path, on
    /// purpose — and `a_fresh_database_saves_without_a_conflict_check` is the
    /// contract that has always said so.
    pub(super) fn of(change: &Changes, store: &Path, baseline: &BTreeMap<PathBuf, String>) -> Self {
        let mut prior = BTreeMap::new();
        let mut contested = BTreeMap::new();
        for relative in change.touched() {
            let path = store.join(relative);
            // Unreadable for any reason reads as absent here, and `present`
            // below is what keeps that from being a licence to overwrite: a
            // file we cannot read but that is undeniably there is contested,
            // not ours to take.
            let current = std::fs::read_to_string(&path).ok();
            let present = current.is_some() || path.exists();
            match baseline.get(relative) {
                Some(loaded) if current.as_deref() != Some(loaded.as_str()) => {
                    contested.insert(relative.clone(), Contest::Changed);
                }
                Some(_) => {}
                None if present && !baseline.is_empty() => {
                    contested.insert(relative.clone(), Contest::Created);
                }
                None => {}
            }
            prior.insert(relative.clone(), current);
        }
        let tip = git::branch_tip(store);
        let branch = match &tip {
            Some(tip) => git::branch_blobs(store, &tip.commit, change.touched()),
            None => BTreeMap::new(),
        };
        Inspection {
            prior,
            contested,
            branch,
            tip,
        }
    }

    /// Compare every baseline file of a bound entity, changed by this save or
    /// not, with the disk, and mark a difference as contested.
    fn recheck_bound(
        &mut self,
        store: &Path,
        baseline: &BTreeMap<PathBuf, String>,
        bound: &[BTreeSet<(String, String)>],
    ) {
        for (relative, loaded) in baseline {
            if self.prior.contains_key(relative) {
                continue;
            }
            let entity = entity_of(relative);
            if !bound.iter().any(|set| set.contains(&entity)) {
                continue;
            }
            let current = std::fs::read_to_string(store.join(relative)).ok();
            if current.as_deref() != Some(loaded.as_str()) {
                self.contested.insert(relative.clone(), Contest::Changed);
            }
        }
    }

    /// Whether any contested path belongs to an entity in a bound set.
    fn contests_any(&self, bound: &[BTreeSet<(String, String)>]) -> bool {
        self.contested.keys().any(|path| {
            let entity = entity_of(path);
            bound.iter().any(|set| set.contains(&entity))
        })
    }

    /// The message for the entities that were left alone.
    ///
    /// `the_rest_was_saved` changes the ending and nothing else, and it has to
    /// be said out loud: a partial save that reported only "refusing to save"
    /// would leave a human unable to tell whether their other changes are on
    /// disk or not.
    fn refusal(&self, the_rest_was_saved: bool) -> String {
        let mut lines: Vec<String> = self
            .contested
            .iter()
            .map(|(relative, contest)| match contest {
                Contest::Changed => format!(
                    "{} changed on disk since it was loaded — another forgectl or \
                     workctl process has written to it.",
                    relative.display()
                ),
                Contest::Created => format!(
                    "{} appeared on disk after this plan was loaded — another forgectl \
                     or workctl process created that entity first.",
                    relative.display()
                ),
            })
            .collect();
        lines.push(
            if the_rest_was_saved {
                "Refusing to write over that work, so those entities were left exactly as \
                 they are. Everything else this command changed has been saved and \
                 committed. Re-run this command to apply the rest."
            } else {
                "Refusing to save, because doing so would discard that work. Nothing was \
                 written. Re-run this command."
            }
            .to_string(),
        );
        lines.join("\n")
    }
}

/// Write one file so that a reader sees either all of it or none of it.
///
/// The temporary lands in the same directory as its target, because `rename`
/// is only atomic within a filesystem, and is `fsync`ed before the rename
/// because a rename that beats its own data to disk yields an empty plan file
/// after a power loss — which the store would then read as a corrupt entity
/// and refuse the whole plan for.
///
/// Split into its two halves below because two callers need to do something
/// *between* them — re-read the target and decide whether publishing is still
/// the right thing to do. See [`stage_atomically`].
///
/// Visible to the crate rather than to this module because
/// [`crate::config::update_project`] writes `.forgectl.yaml` outside the
/// store: a config file truncated by a full disk is a repository whose trunk
/// silently became `main`, which is the same failure this exists to prevent.
pub(crate) fn write_atomically(path: &Path, text: &str) -> Result<(), String> {
    let staged = stage_atomically(path, text)?;
    publish_staged(&staged, path)
}

/// The first half of [`write_atomically`]: put `text` in a temporary beside
/// `path`, flush it to the platter, and hand back the temporary's name.
///
/// Separated from the publish so that the two writers with a compare-and-swap
/// to do — [`Changes::apply`] for a plan file, [`sidecar::write`] for
/// `derived.json` and `local.json` — can put the expensive part *before* the
/// check rather than after it. Both of them re-read the target immediately
/// before publishing to catch a writer that arrived since they last looked,
/// and the value of that check is entirely a matter of how much runs between
/// it and the `rename`: with the staging in front, what is left is one
/// syscall; with the staging behind, it would be a create, a write and an
/// `fsync`, which on a busy store is milliseconds and is the window the check
/// was supposed to close.
///
/// The caller owns the temporary from here: it must either [`publish_staged`]
/// it or remove it. Nothing else will — the name is unique per process and per
/// call (see [`temporary_for`]), so a leaked one is invisible to every other
/// writer, and also invisible to the commit, which stages by pathspec.
pub(super) fn stage_atomically(path: &Path, text: &str) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no directory to be written into", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("could not create {}: {}", parent.display(), e))?;
    let tmp = temporary_for(path)?;

    let write = || -> Result<(), String> {
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| format!("could not create {}: {}", tmp.display(), e))?;
        file.write_all(text.as_bytes())
            .map_err(|e| format!("could not write {}: {}", tmp.display(), e))?;
        file.sync_all()
            .map_err(|e| format!("could not flush {}: {}", tmp.display(), e))?;
        Ok(())
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// The second half of [`write_atomically`]: move a staged temporary over its
/// target, in one step no reader can see the middle of.
pub(super) fn publish_staged(staged: &Path, path: &Path) -> Result<(), String> {
    std::fs::rename(staged, path).map_err(|e| {
        let _ = std::fs::remove_file(staged);
        format!(
            "could not rename {} -> {}: {}",
            staged.display(),
            path.display(),
            e
        )
    })
}

/// Re-ask, at the last possible instant, the question [`Inspection::of`] asked
/// at the start of the save: is this path still exactly as we found it?
///
/// This is the write-time half of the concurrency guard, and it exists because
/// the read-time half on its own is a check-then-act. The scan runs, the
/// projection is rendered, the sidecars go down, git is invoked — and the
/// write happens milliseconds later against bytes nobody has looked at since.
/// Three concurrent `forgectl set-handoff x` processes measured out exactly as
/// that shape predicts: two of them exited 0 with no refusal and no error,
/// having written and committed different values for the same field, and only
/// one of those values can exist. Neither process was told, and the ledger has
/// no record that the other ever happened.
///
/// So the answer this gives is not "do I own this entity" — that is
/// [`Inspection::of`]'s question and it has a different shape, keyed on the
/// baseline. This one is narrower and it is about *stability*: whatever was
/// there when we looked must still be there when we publish. A database with
/// an empty baseline (`forgectl import`, which deliberately writes over whatever
/// it finds) is therefore unaffected by this in the ordinary case and still
/// protected in the racing one — it refuses only if somebody writes *during*
/// its save, which is the one case where importing over them would destroy
/// work that was never on disk when the import decided what to write.
///
/// `expected` is `None` only for a path the inspection never read, which
/// cannot happen — it reads the whole change set — and reads as "nothing to
/// compare against, carry on" rather than as an assertion, because a save has
/// no business panicking.
fn still_as_inspected(path: &Path, expected: Option<&Option<String>>) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let now = std::fs::read_to_string(path).ok();
    if &now == expected {
        return Ok(());
    }
    Err(format!(
        "{} was written by another forgectl or workctl process in the moment between \
         this save's conflict check and its own write, so writing it now would discard \
         that work with no record that it ever happened. This command's change has not \
         been applied — re-run this command.",
        path.display()
    ))
}

/// A name for the temporary that no other writer can be using.
///
/// It used to be `.{name}.tmp`, derived from the target alone — which is to
/// say, a path *shared* by every process writing that plan file, which is the
/// same shared-temporary race the old `.forgectl.db.tmp` had and one of the
/// things this feature exists to retire. Two saves reaching the same file both
/// `File::create` it, both write from offset zero into the one inode, and the
/// second `rename` publishes a file that is one process's bytes with the
/// other's tail still hanging off the end. What lands is a plan file that does
/// not parse — and a plan file that does not parse at our own format version
/// refuses the *whole* load, so one torn write locks its owner out of the
/// entire ledger.
///
/// The pid makes the name this process's, and the counter makes it this
/// call's, so two threads of one process cannot collide either. The leading
/// dot and the `.tmp` suffix keep it out of the `*.yaml` index, and staging by
/// pathspec (see [`commit`]) keeps a crashed save's leftover out of the next
/// commit.
pub(super) fn temporary_for(path: &Path) -> Result<PathBuf, String> {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no directory to be written into", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{} has no usable file name", path.display()))?;
    Ok(parent.join(format!(
        ".{}.{}.{}.tmp",
        name,
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )))
}

/// Whether the process `pid` names still exists.
///
/// Asked of the pid inside a staged temporary's name, so that a leftover from
/// a save that was killed mid-publish is not read for ever as "somebody is
/// publishing right now". `/proc` answers it without a `libc` dependency,
/// which is how `crates/supervisor` asks the same kind of question. Where
/// `/proc` is not mounted the answer is that the process is alive, because
/// that is the conservative direction: believing a dead writer is alive costs
/// a bounded wait, and believing a live one is dead costs a lost entry.
fn process_is_alive(pid: u32) -> bool {
    if !Path::new("/proc/self").exists() {
        return true;
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

/// The staged temporaries beside `path` that a live process has written and
/// not yet renamed into place or thrown away.
///
/// This is what makes "is anybody in the middle of publishing this file?"
/// answerable across processes without a lock: [`temporary_for`] puts the
/// writer's pid in the name, and the name exists for exactly the span between
/// that writer staging its bytes and disposing of them. A caller that finds
/// none knows that every rename still to come will be decided by a
/// compare-and-swap against what the file holds *now* — see
/// [`sidecar::publish`], which is the one caller and the reason this is here
/// rather than a duration.
///
/// A name that cannot be read as one of ours is skipped rather than counted:
/// the directory belongs to the user as much as to us, and a stray dotfile
/// they left is not a publish in flight.
pub(super) fn stages_in_flight(path: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Vec::new();
    };
    let prefix = format!(".{name}.");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return false;
            };
            // `.<target>.<pid>.<counter>.tmp`, taken apart from the right
            // because the target's own name has dots in it.
            let Some(rest) = name.strip_prefix(&prefix) else {
                return false;
            };
            let Some(rest) = rest.strip_suffix(".tmp") else {
                return false;
            };
            let Some((pid, _counter)) = rest.rsplit_once('.') else {
                return false;
            };
            pid.parse::<u32>().is_ok_and(process_is_alive)
        })
        .map(|entry| entry.path())
        .collect()
}
