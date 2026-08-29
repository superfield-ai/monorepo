// --- Save ---

/// The longest a commit subject may be. `git log --oneline` and every tool
/// that renders a subject truncate somewhere; 72 is where they agree.
const SUBJECT_LIMIT: usize = 72;

/// The longest the argv echoed into a commit body may be.
///
/// A bound rather than a taste: the body is the value of a single `-m`
/// argument, and one `exec` argument over `MAX_ARG_STRLEN` — 128 KiB on Linux
/// — fails the whole `git commit` with `E2BIG`. 4 KiB is far under that and
/// far over any command a human types, so the cap is invisible in practice and
/// the failure it prevents is total. See [`body_of`].
const BODY_LIMIT: usize = 4_096;

/// The flag every forgectl process uses to hand the store to the next one, and
/// the one thing a commit subject is better off not repeating. See
/// [`subject_of`].
const STORE_FLAG: &str = "--db";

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
///    a permanent one, for entities the user never touched.
/// 7. **write, stage, commit once**, adopting each path into the baseline as
///    it lands so our own write is not a conflict for our next save — and if
///    anything from the write onwards fails, put back exactly what this save
///    touched, baseline included.
pub fn save(store: &Path, db: &Database, state: &mut StoreState) -> Result<(), String> {
    let outcome = match decline_before_locking(store) {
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
    if !is_live_checkout(store)
        && bootstrap(store).map_err(Failure::failed)? == Bootstrapped::Reattached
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

    let completed = completion_dates(store, db, state);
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
        return sidecar::write(store, db, &mut state.sidecars).map_err(Failure::failed);
    }

    // One read of every touched path, answering both of the questions the
    // rest of this function has about it: has somebody else moved it since we
    // loaded, and what is in it right now.
    let before = Inspection::of(&change, store, &state.baseline);
    let change = change.minus_contested(&before);

    if change.is_empty() {
        // Every path this save meant to touch is contested, so there is
        // nothing to write and nothing to undo.
        return Err(Failure::refused(before.refusal(false)));
    }

    // A test-only stop, so that a regression test can put a real concurrent
    // writer exactly here — between the conflict check and the write it is
    // supposed to protect. Nothing in a release build reads this.
    pause_for_tests(PAUSE_BEFORE_WRITING);

    // What actually reached the disk, filled in as it lands. A save that
    // stops half way through is entitled to undo *this* and nothing else —
    // the file it never got to is not its to put back, however sure it is
    // about what used to be in it. See [`reconcile`].
    let mut published = Published::default();
    if let Err(failure) =
        write_and_commit(store, db, &change, &desired, &before, state, &mut published)
    {
        return Err(reconcile(
            store, &published, &desired, &before, state, failure,
        ));
    }

    // Pin what this save filed things under, so that the *next* save of this
    // same database resolves the same dates rather than re-running a ladder
    // whose lower rungs have moved underneath it. Committing here changes the
    // plan repository's own HEAD date, which is one of those rungs.
    state.completed = completed;

    if before.contested.is_empty() {
        return Ok(());
    }
    // The uncontested entities are saved and committed; the caller still has
    // to hear that the rest was not, because the mutation it asked for is
    // still only in memory.
    Err(Failure::refused(before.refusal(true)))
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
fn write_and_commit(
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
    sidecar::write(store, db, &mut state.sidecars).map_err(Failure::failed)?;
    // A test-only stop between the write and the commit, so that a test can
    // put another process's *commit* of the same entity exactly here.
    pause_for_tests(PAUSE_BEFORE_COMMITTING);
    commit(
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
struct Published {
    /// Store-relative path and the blob id of the bytes this save published
    /// there, in the order they landed.
    writes: Vec<(PathBuf, String)>,
    /// Store-relative paths this save removed from the checkout.
    deletes: Vec<PathBuf>,
}

impl Published {
    /// Every path this save actually touched, writes first, in a stable
    /// order.
    fn paths(&self) -> impl Iterator<Item = &PathBuf> {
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
struct Changes {
    /// Paths whose desired bytes differ from the baseline, plus the ones the
    /// baseline has never seen at all.
    writes: Vec<PathBuf>,
    /// Paths the baseline holds that the projection no longer wants. An
    /// archive move is one of these and one write, which is exactly what git
    /// records as a rename.
    deletes: Vec<PathBuf>,
}

impl Changes {
    fn between(baseline: &BTreeMap<PathBuf, String>, desired: &BTreeMap<PathBuf, String>) -> Self {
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
    fn apply(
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
const PLAN_FILE_MODE: &str = "100644";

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
fn entity_of(relative: &Path) -> (String, String) {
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
enum Contest {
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
struct Inspection {
    /// What each touched path held on disk before this save, `None` for one
    /// that was not there.
    ///
    /// This — not `HEAD`, not the projection — is what an undo puts back when
    /// the branch has not moved. See [`reconcile`] for why the distinction is
    /// worth a field.
    prior: BTreeMap<PathBuf, Option<String>>,
    /// The paths another process has moved underneath us, and how. A
    /// `BTreeMap` so a refusal names them in a stable order.
    contested: BTreeMap<PathBuf, Contest>,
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
    branch: BTreeMap<PathBuf, String>,
    /// The commit [`branch`](Self::branch) was read at, and the commit this
    /// save's own commit will name as its parent.
    ///
    /// Read here rather than at commit time so that the blobs and the tip
    /// cannot describe two different moments — a `ls-tree HEAD` straddling
    /// somebody else's `update-ref` would answer for a tree this save never
    /// compared against, which is the one thing the contention check must not
    /// be built on.
    tip: Option<Tip>,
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
    fn of(change: &Changes, store: &Path, baseline: &BTreeMap<PathBuf, String>) -> Self {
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
        let tip = branch_tip(store);
        let branch = match &tip {
            Some(tip) => branch_blobs(store, &tip.commit, change.touched()),
            None => BTreeMap::new(),
        };
        Inspection {
            prior,
            contested,
            branch,
            tip,
        }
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
fn stage_atomically(path: &Path, text: &str) -> Result<PathBuf, String> {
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
fn publish_staged(staged: &Path, path: &Path) -> Result<(), String> {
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
fn temporary_for(path: &Path) -> Result<PathBuf, String> {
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
fn stages_in_flight(path: &Path) -> Vec<PathBuf> {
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

