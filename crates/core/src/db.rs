include!("db_header.rs");
mod completion;

impl Database {
    pub fn new() -> Self {
        Self::default()
    }

    /// The configuration resolved for this invocation. See [`crate::config`].
    pub fn config(&self) -> &crate::config::Config {
        &self.config
    }

    /// Attach a resolved configuration.
    ///
    /// [`load`](Self::load) resolves one itself, so the only callers are
    /// `forgectl`, which has already resolved one to find the store it is about to
    /// load, and tests that want a layer without a filesystem.
    pub fn set_config(&mut self, config: crate::config::Config) {
        self.config = config;
    }

    /// The trunk branch: the configuration if any layer sets it, then the
    /// deprecated plan-store copy, then `"main"`.
    ///
    /// The plan-store copy sits between the configuration and the built-in
    /// default rather than beside either, because it is a value somebody
    /// really did set — just in the place this split moved away from. Out-voted
    /// by every configuration layer, and `show-default-branch` says so out loud
    /// when it is what answered.
    pub fn effective_default_branch(&self) -> &str {
        if self.config.trunk.is_set() {
            return &self.config.trunk.value;
        }
        if !self.default_branch.is_empty() {
            return &self.default_branch;
        }
        "main"
    }

    /// Which layer [`effective_default_branch`](Self::effective_default_branch)
    /// took its answer from.
    pub fn trunk_source(&self) -> crate::config::Layer {
        if self.config.trunk.is_set() {
            return self.config.trunk.layer;
        }
        if !self.default_branch.is_empty() {
            return crate::config::Layer::PlanStore;
        }
        crate::config::Layer::Default
    }

    /// The CI command, on the same terms as the trunk: configuration first,
    /// then the deprecated plan-store copy, then nothing at all. Empty means
    /// no CI is configured, which is what `run-ci` refuses on.
    pub fn effective_ci_command(&self) -> &str {
        if self.config.ci_command.is_set() {
            return &self.config.ci_command.value;
        }
        &self.ci_command
    }

    /// Which layer [`effective_ci_command`](Self::effective_ci_command) took
    /// its answer from.
    pub fn ci_command_source(&self) -> crate::config::Layer {
        if self.config.ci_command.is_set() {
            return self.config.ci_command.layer;
        }
        if !self.ci_command.is_empty() {
            return crate::config::Layer::PlanStore;
        }
        crate::config::Layer::Default
    }

    /// The image `run_ci` confines the CI command in: `ci.image`, falling
    /// back to the agent's `sandbox.image`, or empty when neither is set —
    /// see [`crate::config::Config::effective_ci_image`]. `run_ci` refuses by
    /// name on empty rather than running the command unconfined
    /// (`ci-runs-unconfined`).
    pub fn effective_ci_image(&self) -> &str {
        self.config.effective_ci_image()
    }

    /// Environment variable names forwarded into the CI container. Empty by
    /// default, which is the point: no ambient variable reaches the
    /// container unless it is named here.
    pub fn ci_env_names(&self) -> &[String] {
        &self.config.ci_env.value
    }

    /// Extra `docker run` flags for the CI container — the cache-mount
    /// escape hatch (`ci.docker_args`); empty by default.
    pub fn ci_docker_args(&self) -> &[String] {
        &self.config.ci_docker_args.value
    }

    pub fn add_feature(&mut self, feature: Feature) {
        self.features.insert(feature.id.clone(), feature);
    }

    /// A feature, ready to be changed.
    ///
    /// The wake is not an optimisation and it is not optional: see
    /// [`wake_feature`].
    ///
    /// [`wake_feature`]: Self::wake_feature
    pub fn get_feature_mut(&mut self, id: &str) -> Option<&mut Feature> {
        if let Err(why) = self.wake_feature(id) {
            eprintln!("{}", why);
            return None;
        }
        self.features.get_mut(id)
    }

    pub fn add_group(&mut self, group: Group) {
        self.groups.insert(group.id.clone(), group);
    }

    pub fn add_group_simple(&mut self, id: &str, name: &str) {
        self.add_group(Group {
            id: id.to_string(),
            name: name.to_string(),
            goal: String::new(),
            archived_at: None,
            children: Vec::new(),
            depends_on: Vec::new(),
            completion: crate::types::CompletionRule::AllChildrenDone,
            parallelizable: false,
            serialization_reason: None,
            parallel_groups: Vec::new(),
            scout_feature_id: None,
        });
    }

    pub fn assign_feature(&mut self, feature_id: &str, group_id: &str) -> Result<(), String> {
        if !self.features.contains_key(feature_id) {
            return Err(format!("feature {} not found", feature_id));
        }
        if !self.groups.contains_key(group_id) {
            return Err(format!("group {} not found", group_id));
        }
        let child = GroupChild::Feature(feature_id.to_string());
        if let Some(group) = self.get_group_mut(group_id) {
            if !group.children.contains(&child) {
                group.children.push(child);
            }
        }
        Ok(())
    }

    /// A group, ready to be changed. Wakes first, for the reason
    /// [`wake_feature`] gives.
    ///
    /// [`wake_feature`]: Self::wake_feature
    pub fn get_group_mut(&mut self, id: &str) -> Option<&mut Group> {
        if let Err(why) = self.wake_group(id) {
            eprintln!("{}", why);
            return None;
        }
        self.groups.get_mut(id)
    }

    /// Nest `child_id` inside `parent_id`. No cycle rejection here — same
    /// convention as feature dependencies (`has_cycle`/`validate_feature`):
    /// mutation never refuses, `validate_group` is what surfaces a cycle.
    /// The one exception is direct self-containment, rejected inline since
    /// it's a free O(1) check and never a legitimate group shape.
    pub fn add_child_group(&mut self, parent_id: &str, child_id: &str) -> Result<(), String> {
        if parent_id == child_id {
            return Err(format!("group {} cannot contain itself", parent_id));
        }
        if !self.groups.contains_key(parent_id) {
            return Err(format!("group {} not found", parent_id));
        }
        if !self.groups.contains_key(child_id) {
            return Err(format!("group {} not found", child_id));
        }
        let child = GroupChild::Group(child_id.to_string());
        if let Some(parent) = self.get_group_mut(parent_id) {
            if !parent.children.contains(&child) {
                parent.children.push(child);
            }
        }
        Ok(())
    }

    pub fn remove_child_group(&mut self, parent_id: &str, child_id: &str) {
        if let Some(parent) = self.get_group_mut(parent_id) {
            parent
                .children
                .retain(|c| c != &GroupChild::Group(child_id.to_string()));
        }
    }

    /// Groups whose `children` list this group's id — the derived
    /// replacement for the old stored `Phase.release_id` pointer.
    pub fn group_parents(&self, group_id: &str) -> Vec<String> {
        let target = GroupChild::Group(group_id.to_string());
        self.groups
            .values()
            .filter(|g| g.children.contains(&target))
            .map(|g| g.id.clone())
            .collect()
    }

    /// Load a plan store.
    ///
    /// A delegation: everything about the on-disk shape lives in
    /// [`crate::plan`], and this signature is what keeps that true of the
    /// whole tree above it — no call site knows the ledger stopped being one
    /// opaque binary blob.
    ///
    /// The contract is unchanged from the blob: a `path` that does not exist
    /// is an empty database and nothing is created, so a read-only invocation
    /// in an unrelated repository leaves no plan store behind. What is new is
    /// that a *damaged* store still refuses to load rather than loading
    /// partially, and that a store written by a newer forgectl loads anyway.
    /// The configuration is resolved here rather than in [`crate::plan::load`],
    /// which stays a pure store reader: every one of this function's callers
    /// gets a correct trunk and CI command with no edit, and `Database::new()`
    /// in the plan tests still touches neither git nor the environment. The
    /// cost is one `git rev-parse` per load; `forgectl` pays it once by going
    /// through [`load_with_config`](Self::load_with_config) with the
    /// configuration it already had to resolve to find this path.
    pub fn load(path: &Path) -> Result<Self, String> {
        let config = crate::config::resolve_from_process(&crate::config::Overrides::default())?;
        Self::load_with_config(path, config)
    }

    /// [`load`](Self::load) for a caller that has already resolved the
    /// configuration — which `forgectl` has, because `--db` and the project file's
    /// `plan_path` are what told it which store to load.
    pub fn load_with_config(path: &Path, config: crate::config::Config) -> Result<Self, String> {
        let (mut db, state) = crate::plan::load(path)?;
        db.store = std::cell::RefCell::new(state);
        db.config = config;
        Ok(db)
    }

    /// Write the database out.
    ///
    /// A delegation, like `load`, and the same reason: the whole shape of the
    /// store lives in [`crate::plan`], so that no caller above this line knows
    /// the ledger stopped being one blob. All eleven `db.save(...)` sites in
    /// workctl, the four the flow engine makes after every agent turn, and
    /// `import_database` are unchanged.
    ///
    /// What changed underneath is worth knowing at this level anyway, because
    /// it is why those unchanged call sites are safe: a save *projects* the
    /// database onto the bytes each plan file should hold and writes only what
    /// differs. A command that touched nothing but derived state — every sync,
    /// every claim — produces no difference, so it writes the node-local
    /// sidecars and returns without a single git subprocess. A command that
    /// did change the plan writes what changed and records it as exactly one
    /// commit.
    ///
    /// One thing a caller does have to know about, because it changes what a
    /// call to this can *cost*: a save takes the store's write lock and holds
    /// it until it returns, so a save made while another process is writing
    /// the same store blocks until that one is done, and refuses — with the
    /// retryable outcome — if it is still waiting a minute later. Nothing
    /// above this line locks, and `load` never does, precisely so that a
    /// process holding a `Database` open for minutes does not exclude the
    /// children it spawns. See [`crate::plan::save`].
    ///
    /// `&self` with the store state behind a `RefCell` is what keeps the
    /// signature: the baseline a save adopts afterwards is bookkeeping about
    /// the file, not a change to the database.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut state = self.store.borrow_mut();
        crate::plan::save(path, self, &mut state)
    }

    /// What the most recent [`save`](Self::save) did — and, if it did not
    /// happen, whether running the same command again would make it happen.
    ///
    /// `save` returns `Result<(), String>` and is pinned to that shape, so a
    /// caller who wants to *act* on a failure rather than print it has nothing
    /// to branch on but prose. This is the branch. It matters because every
    /// `forgectl` mutation used to print its save failure and exit 0: a refused
    /// mutation, a store at a format this build must not write, and a clean
    /// success were one event to the plugin's commands, to `workctl`'s
    /// subprocess hand-offs and to the supervisor, while the mutation itself
    /// lived only in the memory of a process about to exit.
    ///
    /// See [`plan::SaveOutcome`](crate::plan::SaveOutcome) for where the line
    /// between the two failing answers is drawn. A database that has never
    /// been saved answers `Saved`, because "nothing has gone wrong" is the
    /// truth about it.
    pub fn last_save_outcome(&self) -> crate::plan::SaveOutcome {
        self.store.borrow().last_save
    }

    /// Make the next [`save`](Self::save) to `path` *replace* what is there
    /// rather than merge into it.
    ///
    /// A save deletes the files its baseline holds and its projection does
    /// not, so a database that never loaded — an import's, built from a JSON
    /// envelope — has nothing to delete and leaves every entity already on
    /// disk in place. That is a merge wearing the word "overwrite", and on the
    /// one command that exists for disaster recovery it silently resurrects
    /// whatever the backup was taken to be rid of.
    ///
    /// `&self` for the same reason `save` takes it: which bytes the store held
    /// a moment ago is bookkeeping about the file, not a change to the model.
    /// Deliberately **not** folded into `save`: a save that adopted the disk
    /// as its own baseline would be a save with no concurrency check left in
    /// it, since the check is precisely a comparison against what this
    /// database read. Replacing is a thing a caller asks for out loud.
    pub fn adopt_store_baseline(&self, path: &Path) -> Result<(), String> {
        let mut state = self.store.borrow_mut();
        crate::plan::adopt_baseline(path, &mut state)
    }

    // --- The archive ---

    /// Read an archived feature's file and put the real record in place of the
    /// stub the load left there.
    ///
    /// A no-op — and `Ok(())` — for an id that is active, already thawed, or
    /// not in this database at all, which is what lets a caller thaw before it
    /// knows whether it needs to.
    ///
    /// **A thaw does not make the record writable, and that is the point.** It
    /// stays out of the projection and out of the baseline, so the save that
    /// follows leaves its file byte for byte as it found it. `show-feature`,
    /// `plan-position` and `export` may therefore read the whole archive for
    /// free: without the separation, reading a record would admit it to the
    /// projection, where it is re-emitted from the model rather than copied —
    /// and an archived file written by an older format version, edited by a
    /// human, or moved by hand would be silently rewritten by a query.
    /// [`wake_feature`](Self::wake_feature) is what mutation calls instead.
    ///
    /// The derived half of the record survives the swap. `load` hydrates
    /// `derived.json` onto the *stub*, and the plan file carries none of those
    /// fields by construction, so replacing the record with the file's own
    /// would zero `branch_sha`, `merge_commit`, the CI results and the review
    /// verdict — and the next `sidecar::write` would read that as this process
    /// having deleted the entry and drop it from disk. `merge_commit` has no
    /// other copy for an archived feature: the plan file records the *outcome*,
    /// not the sha.
    pub fn thaw_feature(&mut self, id: &str) -> Result<(), String> {
        let mut state = self.store.borrow_mut();
        let Some(mut feature) = crate::plan::thaw_feature(&mut state, id)? else {
            return Ok(());
        };
        if let Some(hydrated) = self.features.get(id) {
            crate::plan::sidecar::DerivedFeature::from_feature(hydrated).apply(&mut feature);
        }
        self.features.insert(id.to_string(), feature);
        Ok(())
    }

    /// [`thaw_feature`](Self::thaw_feature) for a group. A group has no
    /// derived half, so there is nothing to carry across.
    pub fn thaw_group(&mut self, id: &str) -> Result<(), String> {
        let mut state = self.store.borrow_mut();
        if let Some(group) = crate::plan::thaw_group(&mut state, id)? {
            self.groups.insert(id.to_string(), group);
        }
        Ok(())
    }

    /// Read an archived feature *and* hand its file to the next save, so a
    /// change to it is written and a move of it is a move.
    ///
    /// An archived record loads as a stub: its id, the month it is filed
    /// under, and every other field empty for want of reading. Handing that
    /// out mutably is the one way a deferred read can lose work — a
    /// `group-add-feature` against an archived group would append to an empty
    /// child list, and a record that is never projected takes the new child
    /// down with it, silently, while the command prints success. So every
    /// `&mut` accessor comes through here, and one that cannot read the file
    /// refuses the reference rather than handing back the stub.
    ///
    /// A no-op for anything already in memory, which is everything but an
    /// archived record nobody has asked about yet.
    pub fn wake_feature(&mut self, id: &str) -> Result<(), String> {
        self.thaw_feature(id)?;
        crate::plan::wake_feature(&mut self.store.borrow_mut(), id)
    }

    /// [`wake_feature`](Self::wake_feature) for a group.
    pub fn wake_group(&mut self, id: &str) -> Result<(), String> {
        self.thaw_group(id)?;
        crate::plan::wake_group(&mut self.store.borrow_mut(), id)
    }

    /// Thaw every archived group, and say so rather than failing when one of
    /// them cannot be read.
    ///
    /// Groups are the one thing a question about a single archived *feature*
    /// still needs all of: a feature's parent is found by scanning every
    /// group's `children` for a reference to it, and a stub group's children
    /// are empty. There are as many groups as the plan has structure, not as
    /// many as it has history, so this is bounded by shape rather than by age.
    ///
    /// Reading every group is also why a failure here must not be fatal. One
    /// archived group written by a newer forgectl, or one corrupt file, would
    /// otherwise refuse `plan-position` and `validate-feature` for ids that
    /// have nothing to do with it — the opposite of what an archived file's
    /// own diagnostic promises, which is that only the commands needing *that*
    /// record are refused. The unreadable group keeps its stub, its complaint
    /// goes to stderr, and every other group answers.
    pub fn thaw_groups(&mut self) {
        let ids = crate::plan::dormant_group_ids(&self.store.borrow());
        for id in ids {
            if let Err(why) = self.thaw_group(&id) {
                eprintln!("{}", why);
            }
        }
    }

    /// Thaw the whole archive — what `export` needs, because an export that
    /// silently dropped everything that ever shipped would make
    /// `export | import` a data-loss operation rather than a backup.
    pub fn thaw_all(&mut self) -> Result<(), String> {
        self.thaw_groups();
        let ids = crate::plan::dormant_feature_ids(&self.store.borrow());
        for id in ids {
            self.thaw_feature(&id)?;
        }
        Ok(())
    }

    /// Take a `wontfix` feature back out of the archive and into the active
    /// set.
    ///
    /// The file movement is not done here and does not need to be: the save
    /// projects every record it has been given onto the path its completion
    /// date implies, so a feature that is no longer done renders to
    /// `features/<id>.yaml`, the wake put
    /// `archive/<YYYY>/<MM>/features/<id>.yaml` into the baseline, and the
    /// write and the delete land together as one commit that git reads as a
    /// rename.
    ///
    /// Its groups follow it out one at a time and only if they have to. Every
    /// archived group is *read*, because a group that is no longer complete
    /// has to move and there is no way to know which those are without its
    /// children; only the ones that actually stopped being complete are then
    /// woken. Waking all of them instead would re-emit every archived group
    /// file from the model in the same commit as the reopen, which for a file
    /// this build's emitter did not produce is a rewrite of history nobody
    /// asked for.
    ///
    /// **`Merged` is refused, deliberately.** Merged-ness is derived from git —
    /// a `merge_commit`, or the `merge: <id>` subject on trunk — so reopening
    /// a merged feature would be overturned by the next `recompute_status`,
    /// and the record would go straight back into the archive with a status
    /// nobody asked for. Work that follows a merge is new work.
    ///
    /// The status it comes back at is `Proposed` rather than whatever it was
    /// before it was dropped: the derived state that would justify anything
    /// higher — a branch, a green CI run, a review — is stale by however long
    /// the feature spent in the archive, and `recompute_status` lifts it again
    /// as those facts come back.
    pub fn reopen_feature(&mut self, id: &str) -> Result<(), String> {
        // The feature's own record first, and only that one. Reading every
        // archived group before knowing whether the id even exists would make
        // a typo pay for the whole group archive — and refuse outright if any
        // of it were unreadable.
        self.thaw_feature(id)?;

        let Some(feature) = self.features.get(id) else {
            return Err(format!("feature '{}' not found", id));
        };
        match feature.status {
            FeatureStatus::Wontfix => {}
            FeatureStatus::Merged => {
                return Err(format!(
                    "'{}' was merged, and merged is read back from git rather than \
                     recorded, so reopening it would not stick — the next sync would \
                     put it straight back. Work that follows a merge is a new feature.",
                    id
                ));
            }
            other => {
                return Err(format!(
                    "'{}' is {} — it is already in the active set, so there is nothing \
                     to reopen.",
                    id, other
                ));
            }
        }

        // The group tree has to be real before the question "which groups are
        // no longer complete" can be asked of it at all.
        self.thaw_groups();
        self.wake_feature(id)?;
        let feature = self
            .features
            .get_mut(id)
            .expect("the record was just thawed");
        feature.status = FeatureStatus::Proposed;
        feature.archived_at = None;

        let archived_groups = crate::plan::dormant_group_ids(&self.store.borrow());
        for group_id in archived_groups {
            if dag::group_complete(&self.features, &self.groups, &group_id) {
                continue;
            }
            self.wake_group(&group_id)?;
            if let Some(group) = self.groups.get_mut(&group_id) {
                group.archived_at = None;
            }
        }
        Ok(())
    }

    /// Delete a feature's record from the plan, or refuse and name what still
    /// points at it.
    ///
    /// The verb the ledger was missing. Records went in — [`add_feature`] for
    /// `add-feature`, [`adhoc_start`] for `adhoc-start` and `capture`,
    /// `import_database` for a whole plan at once — and nothing took one out,
    /// so the only cleanup available for a record that should never have
    /// existed — a mistyped id, a throwaway from exercising the CLI, a
    /// duplicate filed by two sessions — was `set-status <id> wontfix`. That
    /// is a different statement: `wontfix` records a decision taken about real
    /// work, which is why [`reopen_feature`](Self::reopen_feature) can undo it
    /// and why `archive-status` counts it. Reach for `wontfix` when the work
    /// was real and the answer was no; reach for this when the record is junk.
    ///
    /// [`add_feature`]: Self::add_feature
    /// [`adhoc_start`]: Self::adhoc_start
    ///
    /// **A reference in any of the four fields [`references_to`] checks
    /// refuses the removal outright, and there is no `--force`.** The readers
    /// of a dangling id do not agree about what one is, and the ones that
    /// disagree silently are the ones the selection loop runs.
    /// [`dag::feature_deps_closed`] resolves a dependency with
    /// `features.get(dep_id).is_some_and(|d| d.status.is_done())`, so a
    /// dependent whose dependency was deleted is never ready again; and
    /// [`dag::group_complete`] counts a `GroupChild::Feature` through the same
    /// `is_some_and`, so an all-children-done group listing a deleted id can
    /// never complete. Neither says why — both stalls present as "still
    /// waiting". A dangling id *is* reported by name, but only by commands
    /// somebody has to think to run against the one record that holds it:
    /// [`validate_feature`](Self::validate_feature) pushes
    /// `dependency '<id>' not found`, and
    /// [`adhoc_integrate`](Self::adhoc_integrate) refuses with the same
    /// wording. So a `--force` would buy one tidy command at the price of a
    /// stall the selectors report as ordinary waiting. Unwiring first costs
    /// one command and leaves the plan able to explain itself.
    ///
    /// [`references_to`]: Self::references_to
    ///
    /// Every archived record is read before anything is deleted, and an
    /// unreadable one refuses the removal rather than being skipped. A
    /// finished feature's `dependencies` are as much a reference as an open
    /// one's, and an archive loads as stubs whose dependency lists and child
    /// lists are empty — so answering off the stubs would report "nothing
    /// points at it" by not having looked.
    pub fn remove_feature(&mut self, id: &str) -> Result<(), String> {
        // Before any archive is read: an archived feature is already a stub in
        // the map, so an id nobody ever added is refused without opening a
        // file, and a typo pays nothing.
        if !self.features.contains_key(id) {
            return Err(format!(
                "feature '{}' is not in the plan, so there is nothing to remove.",
                id
            ));
        }
        self.read_the_whole_ledger()?;
        let holders = self.references_to(id);
        if !holders.is_empty() {
            return Err(format!(
                "'{}' cannot be removed: {}. Unwire it first — remove-dependency, \
                 group-remove-feature, set-group-scout-feature, remove-parallel-group — \
                 and remove it after. There is no --force: the selectors read a deleted \
                 id as work that has not finished, so the dependent never becomes ready \
                 and the group never completes, and neither stall says why.",
                id,
                holders.join("; "),
            ));
        }
        // The wake is what makes the delete land for an archived record: it
        // puts the file's own bytes into the baseline, and the projection then
        // has nothing to put at that path, so the save writes a deletion. An
        // active record's file is in the baseline already; the wake is a no-op
        // for it. See `plan::wake_feature` and `plan::Dormancy`.
        self.wake_feature(id)?;
        self.features.remove(id);
        Ok(())
    }

    /// Thaw the whole archive strictly, so a question asked of every record in
    /// the plan is answered by every record in the plan.
    ///
    /// [`thaw_all`](Self::thaw_all) is the same walk with a tolerant group
    /// half: [`thaw_groups`](Self::thaw_groups) prints an unreadable group's
    /// complaint to stderr and leaves its stub, which is right for
    /// `plan-position` — one bad file must not refuse an unrelated id — and
    /// wrong here, because a group whose children could not be read is exactly
    /// a group that cannot be asked whether it lists the id being deleted.
    fn read_the_whole_ledger(&mut self) -> Result<(), String> {
        let group_ids = crate::plan::dormant_group_ids(&self.store.borrow());
        for group_id in group_ids {
            self.thaw_group(&group_id)?;
        }
        let feature_ids = crate::plan::dormant_feature_ids(&self.store.borrow());
        for feature_id in feature_ids {
            self.thaw_feature(&feature_id)?;
        }
        Ok(())
    }

    /// Everything in the plan that names `id`, each phrased as the thing that
    /// holds it rather than as the fact that something does.
    ///
    /// Four fields are checked, and they are named here rather than described
    /// as "all of them": `Feature::dependencies`, `Group::children` through
    /// its `GroupChild::Feature` variant, `Group::scout_feature_id`, and
    /// `ParallelGroup::feature_ids` on each of a group's parallel groups.
    ///
    /// The fields that look like they belong here and do not, each for its own
    /// reason.
    ///
    /// - `Feature::parallel_group` is a parallel group's *name*: `set-parallel-group`
    ///   writes whatever `--group` says straight onto it, and no id is looked up.
    /// - `Group::depends_on` and `GroupChild::Group` hold **group** ids —
    ///   `set-group-depends` refuses a value that is not in `db.groups`.
    /// - `ParallelGroup::depends_on` is the field `schema.rs` pins as "dead in
    ///   the tree and still written". `add-parallel-group` is the only thing
    ///   that constructs a `ParallelGroup` outside tests and it sets that field
    ///   to `Vec::new()`; the only other code touching it is `schema.rs`'s
    ///   round-trip, which copies it. So no command can put a feature id there.
    /// - `Database::select_history` and `Database::remediation_attempts` do
    ///   hold feature ids, and are deliberately not consulted: both are
    ///   node-local derived state, written to `derived.json` by
    ///   `plan::sidecar` rather than to the ledger, and a stale entry in
    ///   either stalls nothing. `select_history` is read by `dag::is_spinning`
    ///   and by `Database::is_spinning` — the same walk, currently with no
    ///   callers in the workspace — and both compare ids for equality;
    ///   `remediation_attempts` is read by `Database::remediation_attempts`,
    ///   a `get(..).copied().unwrap_or(0)`, so an entry for an id nobody
    ///   holds reads as zero attempts.
    ///
    /// Sorted, because `features` and `groups` are `HashMap`s and a refusal
    /// whose wording changes between runs is a refusal nobody can test or
    /// diff.
    fn references_to(&self, id: &str) -> Vec<String> {
        let mut holders = Vec::new();
        for (other_id, feature) in &self.features {
            if other_id != id && feature.dependencies.iter().any(|dep| dep == id) {
                holders.push(format!("feature '{}' depends on it", other_id));
            }
        }
        let as_child = GroupChild::Feature(id.to_string());
        for (group_id, group) in &self.groups {
            if group.children.contains(&as_child) {
                holders.push(format!("group '{}' lists it as a child", group_id));
            }
            if group.scout_feature_id.as_deref() == Some(id) {
                holders.push(format!("group '{}' has it as its scout feature", group_id));
            }
            for parallel in &group.parallel_groups {
                if parallel.feature_ids.iter().any(|fid| fid == id) {
                    holders.push(format!(
                        "group '{}' lists it in parallel group '{}'",
                        group_id, parallel.name
                    ));
                }
            }
        }
        holders.sort();
        holders
    }

    /// Whether this feature is in the archive — asked of the *next* save
    /// rather than of the last load.
    ///
    /// Both halves are needed and each catches a different case. `archived_at`
    /// alone would still call a reopened feature archived, because clearing it
    /// is not what moves the file; `is_done` alone would call a feature merged
    /// thirty seconds ago archived, when its file has not moved yet and will
    /// not until this command saves. The save places files from exactly these
    /// two facts, so a listing that reads them never disagrees with what the
    /// store is about to hold.
    pub fn feature_archived(&self, id: &str) -> bool {
        self.features
            .get(id)
            .is_some_and(|f| f.archived_at.is_some() && f.status.is_done())
    }

    /// [`feature_archived`](Self::feature_archived) for a group. A group is
    /// never archived by anyone's decision — it follows its features in, and
    /// comes back out the moment one of them is not done — so completeness is
    /// the second half here in place of `is_done`.
    pub fn group_archived(&self, id: &str) -> bool {
        self.groups.get(id).is_some_and(|g| g.archived_at.is_some())
            && dag::group_complete(&self.features, &self.groups, id)
    }

    /// What the archive holds, by the month each record is filed under.
    ///
    /// Built from the records already in the maps, so it costs no I/O at all
    /// and spawns no git: a load has already read the archive's directory
    /// names, which is the whole of what this reports.
    ///
    /// The membership test is [`feature_archived`] and [`group_archived`]
    /// rather than `archived_at.is_some()`, so that this and the count of what
    /// is *not* here are two halves of one partition. They come apart
    /// otherwise: a group that has just had its last feature reopened still
    /// carries the date it was filed under — clearing that is not what moves
    /// its file — and would be counted as both archived and active by the same
    /// report.
    ///
    /// [`feature_archived`]: Self::feature_archived
    /// [`group_archived`]: Self::group_archived
    pub fn archive_index(&self) -> BTreeMap<(i64, u32), ArchiveMonth> {
        let mut months: BTreeMap<(i64, u32), ArchiveMonth> = BTreeMap::new();
        for (id, feature) in &self.features {
            if let Some(at) = feature.archived_at.filter(|_| self.feature_archived(id)) {
                months
                    .entry(crate::plan::schema::utc_year_month(at))
                    .or_default()
                    .features
                    .push(id.clone());
            }
        }
        for (id, group) in &self.groups {
            if let Some(at) = group.archived_at.filter(|_| self.group_archived(id)) {
                months
                    .entry(crate::plan::schema::utc_year_month(at))
                    .or_default()
                    .groups
                    .push(id.clone());
            }
        }
        for month in months.values_mut() {
            month.features.sort();
            month.groups.sort();
        }
        months
    }

    // --- DAG queries ---

    pub fn group_complete(&self, group_id: &str) -> bool {
        dag::group_complete(&self.features, &self.groups, group_id)
    }

    pub fn group_blocked(&self, group_id: &str) -> Vec<String> {
        dag::group_blocked(&self.features, &self.groups, group_id)
    }

    pub fn has_group_depends_cycle(&self, group_id: &str, dep: &str) -> bool {
        dag::has_group_depends_cycle(&self.groups, group_id, dep)
    }

    pub fn has_group_containment_cycle(&self, group_id: &str, child: &str) -> bool {
        dag::has_group_containment_cycle(&self.groups, group_id, child)
    }

    pub fn validate_group(&self, group_id: &str) -> Vec<String> {
        let mut errs = Vec::new();
        match self.groups.get(group_id) {
            None => {
                errs.push(format!("group '{}' not found", group_id));
            }
            Some(g) => {
                if g.goal.is_empty() {
                    errs.push("missing goal".to_string());
                }
                for dep in &g.depends_on {
                    if !self.groups.contains_key(dep) {
                        errs.push(format!("depends on nonexistent group '{}'", dep));
                    }
                    if self.has_group_depends_cycle(group_id, dep) {
                        errs.push(format!("depends_on '{}' creates a cycle", dep));
                    }
                }
                for child in &g.children {
                    match child {
                        GroupChild::Feature(fid) => {
                            if !self.features.contains_key(fid) {
                                errs.push(format!("references missing feature '{}'", fid));
                            }
                        }
                        GroupChild::Group(gid) => {
                            if !self.groups.contains_key(gid) {
                                errs.push(format!("references missing group '{}'", gid));
                            }
                            if self.has_group_containment_cycle(group_id, gid) {
                                errs.push(format!("contains '{}', which creates a cycle", gid));
                            }
                        }
                    }
                }
            }
        }
        errs
    }

    pub fn feature_deps_closed(&self, feature_id: &str) -> bool {
        self.features.get(feature_id).is_some_and(|f| {
            f.dependencies.iter().all(|dep_id| {
                self.features
                    .get(dep_id)
                    .is_some_and(|d| d.status.is_done())
            })
        })
    }

    pub fn has_cycle(&self, feature_id: &str, dep: &str) -> bool {
        dag::has_cycle(&self.features, feature_id, dep)
    }

    pub fn status_transition_valid(from: FeatureStatus, to: FeatureStatus) -> bool {
        if to == FeatureStatus::Wontfix || to == FeatureStatus::Merged {
            return true;
        }
        to.ordinal() > from.ordinal()
    }

    pub fn ready_features(&self) -> Vec<String> {
        dag::ready_features(&self.features, &self.groups)
    }

    /// `ready_features`, excluding anything currently claimed by someone
    /// other than `caller`. What `show-ready` uses so a feature someone else
    /// currently holds doesn't show as available.
    pub fn ready_features_for(&self, caller: Option<&str>, now: u64) -> Vec<String> {
        dag::ready_features_for(&self.features, &self.groups, caller, now)
    }

    pub fn check_merge_ready(&self, feature_id: &str) -> Vec<&'static str> {
        let required = &self.config.required_checks.value;
        // Zero filesystem reads for the pre-existing shape (`required_checks`
        // unset, which is every project before `ci-results-keyed-by-config`
        // and every one that has not opted in since): the vector this feeds
        // `dag::check_merge_ready` is empty without ever looking, so this
        // stays exactly as cheap as it always was for `show-plan`'s per-
        // feature loop. Only a project that has named steps pays for the
        // lookup, and only for those steps.
        let steps_at = if required.is_empty() {
            Vec::new()
        } else {
            self.required_step_results(feature_id, required)
        };
        dag::check_merge_ready(
            &self.features,
            feature_id,
            self.config.ci_require_test_evidence.value,
            required,
            &steps_at,
        )
    }

    /// For each name in `required`, the result recorded at this feature's
    /// branch sha under the project's *current* CI configuration — a
    /// workflow definition that has since changed, or an image that has,
    /// simply has no file at that path (`crate::plan::results::ResultKey`),
    /// so it is silently absent from what comes back rather than being
    /// compared and rejected. `check_merge_ready`'s `required-check-missing`
    /// is what a caller sees for both "never ran" and "ran under an old key".
    fn required_step_results(
        &self,
        feature_id: &str,
        required: &[String],
    ) -> Vec<(String, Option<String>, crate::types::StepConclusion)> {
        let Some(f) = self.features.get(feature_id) else {
            return Vec::new();
        };
        let Some(sha) = f.branch_sha.clone() else {
            return Vec::new();
        };
        let Some(store) = self.config.store_path.clone() else {
            return Vec::new();
        };
        let key = crate::plan::results::ResultKey {
            sha,
            workflow: crate::plan::results::WORKFLOW_NAME.to_string(),
            workflow_hash: self.config.ci_workflow_hash(),
            image: self.config.effective_ci_image().to_string(),
        };
        required
            .iter()
            .filter_map(|step| {
                crate::plan::results::read_step_result(&store, &key, step)
                    .map(|record| (step.clone(), Some(record.sha), record.conclusion))
            })
            .collect()
    }

    /// The ready set in pick order. See `dag::ready_ordered`.
    pub fn ready_ordered(&self, caller: Option<&str>, now: u64) -> Vec<String> {
        crate::dag::ready_ordered(
            &self.features,
            &self.groups,
            &self.select_history,
            caller,
            now,
        )
    }

    pub fn select_next(&self, caller: Option<&str>, now: u64) -> Option<String> {
        dag::select_next(
            &self.features,
            &self.groups,
            &self.select_history,
            caller,
            now,
        )
    }

    pub fn select_batch(
        &self,
        caller: Option<&str>,
        now: u64,
        max_speculative: usize,
    ) -> Vec<String> {
        self.select_batch_with_skips(caller, now, max_speculative)
            .picks
    }

    /// [`Database::select_batch`], plus the eligible candidates whose declared
    /// touchpoints kept them out of the wave.
    pub fn select_batch_with_skips(
        &self,
        caller: Option<&str>,
        now: u64,
        max_speculative: usize,
    ) -> dag::SelectedBatch {
        dag::select_batch_with_skips(
            &self.features,
            &self.groups,
            &self.select_history,
            caller,
            now,
            max_speculative,
        )
    }

    /// [`Database::select_batch_with_skips`], plus the full reason for every
    /// ready candidate the wave left out. See [`dag::select_batch_explain`].
    pub fn select_batch_explain(
        &self,
        caller: Option<&str>,
        now: u64,
        max_speculative: usize,
    ) -> dag::BatchExplanation {
        dag::select_batch_explain(
            &self.features,
            &self.groups,
            &self.select_history,
            caller,
            now,
            max_speculative,
        )
    }

    pub fn record_select(&mut self, feature_id: &str) {
        let sha = self
            .features
            .get(feature_id)
            .and_then(|f| f.branch_sha.clone())
            .unwrap_or_default();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.select_history.push(SelectRecord {
            feature_id: feature_id.to_string(),
            branch_sha: sha,
            timestamp: ts,
        });
        let max_history = 20;
        if self.select_history.len() > max_history {
            let drain = self.select_history.len() - max_history;
            self.select_history.drain(..drain);
        }
    }

    pub fn is_spinning(&self, feature_id: &str, threshold: usize) -> bool {
        let recent: Vec<&SelectRecord> = self
            .select_history
            .iter()
            .rev()
            .filter(|r| r.feature_id == feature_id)
            .take(threshold)
            .collect();
        if recent.len() < threshold {
            return false;
        }
        let sha = &recent[0].branch_sha;
        recent.iter().all(|r| r.branch_sha == *sha)
    }

    pub fn remediation_attempts(&self, feature_id: &str) -> u32 {
        self.remediation_attempts
            .get(feature_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn record_remediation(&mut self, feature_id: &str) -> u32 {
        let attempts = self
            .remediation_attempts
            .entry(feature_id.to_string())
            .or_insert(0);
        *attempts += 1;
        *attempts
    }

    pub fn clear_remediation(&mut self, feature_id: &str) {
        self.remediation_attempts.remove(feature_id);
    }

    pub fn validate_feature(&self, feature_id: &str) -> Vec<String> {
        let mut errs = Vec::new();
        match self.features.get(feature_id) {
            None => {
                errs.push(format!("feature '{}' not found", feature_id));
            }
            Some(f) => {
                if f.risk == 0 || f.risk > 10 {
                    errs.push(format!("risk {} out of range 1-10", f.risk));
                }
                if f.acceptance_criteria.is_empty() {
                    errs.push("missing acceptance_criteria".to_string());
                }
                if f.test_plan.is_empty() {
                    errs.push("missing test_plan".to_string());
                }
                if f.problem.is_empty() {
                    errs.push("missing problem".to_string());
                }
                errs.extend(dag::touchpoint_findings(f));
                if f.branch_name.is_empty() {
                    errs.push("missing branch_name".to_string());
                }
                for dep in &f.dependencies {
                    if !self.features.contains_key(dep) {
                        errs.push(format!("dependency '{}' not found", dep));
                    }
                    if self.has_cycle(feature_id, dep) {
                        errs.push(format!("dependency '{}' creates a cycle", dep));
                    }
                }
                let as_child = GroupChild::Feature(feature_id.to_string());
                if !self.groups.values().any(|g| g.children.contains(&as_child)) {
                    errs.push("not assigned to any group".to_string());
                }
            }
        }
        errs
    }

    pub fn group_position(&self, feature_id: &str) -> Option<String> {
        dag::group_position(&self.features, &self.groups, feature_id)
    }

    pub fn bump_to_soonest(&mut self, feature_id: &str) -> Result<String, String> {
        let target_group = dag::bump_to_soonest(&self.features, &self.groups, feature_id)
            .ok_or_else(|| {
                format!(
                    "{}: no sooner group available (deps not closed or already in earliest)",
                    feature_id
                )
            })?;
        let fid = feature_id.to_string();
        let gid = target_group.clone();
        let child = GroupChild::Feature(fid.clone());
        // Remove from every group that currently holds it
        for group in self.groups.values_mut() {
            group.children.retain(|c| c != &child);
        }
        // Add to target group
        if let Some(group) = self.get_group_mut(&gid) {
            group.children.push(child);
        }
        Ok(format!("{}: bumped to group {}", fid, gid))
    }

    pub fn bump_now(&mut self, feature_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get_mut(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        if f.status.is_done() {
            return Err(format!("{}: already done", feature_id));
        }
        f.bumped_now = true;
        Ok(format!("{}: marked for immediate execution", feature_id))
    }

    pub fn clear_bump_now(&mut self, feature_id: &str) {
        if let Some(f) = self.features.get_mut(feature_id) {
            f.bumped_now = false;
        }
    }

    pub fn adhoc_start(&mut self, feature_id: &str, branch_name: &str) -> Result<String, String> {
        if self.features.contains_key(feature_id) {
            return Err(format!("feature {} already exists", feature_id));
        }
        let feature = Feature {
            id: feature_id.to_string(),
            problem: format!("adhoc: {}", feature_id),
            branch_name: branch_name.to_string(),
            status: FeatureStatus::InProgress,
            archived_at: None,
            acceptance_criteria: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: true,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 3,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: true,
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
        self.add_feature(feature);
        Ok(format!(
            "adhoc feature {} created (branch: {})",
            feature_id, branch_name
        ))
    }

    pub fn adhoc_integrate(&mut self, feature_id: &str, group_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        if !f.adhoc {
            return Err(format!("{}: not an adhoc feature", feature_id));
        }
        if !self.groups.contains_key(group_id) {
            return Err(format!("group {} not found", group_id));
        }
        // Validate deps
        let deps: Vec<String> = f.dependencies.clone();
        for dep in &deps {
            if !self.features.contains_key(dep) {
                return Err(format!("dependency '{}' not found", dep));
            }
        }
        let fid = feature_id.to_string();
        let gid = group_id.to_string();
        let f = self.features.get_mut(&fid).unwrap();
        f.adhoc = false;
        let child = GroupChild::Feature(fid.clone());
        if let Some(group) = self.get_group_mut(&gid) {
            if !group.children.contains(&child) {
                group.children.push(child);
            }
        }
        Ok(format!("{}: integrated into group {}", fid, gid))
    }

    // --- Flow control ---

    /// Register a flow, always as a new `Live` version.
    ///
    /// `vendor` is the flow's own default vendor override (used when another
    /// flow nest-runs this one via `@skill:<id>`); `None` means "inherit
    /// whatever vendor the referencing execution is already using".
    pub fn register_flow(
        &mut self,
        id: &str,
        name: &str,
        vendor: Option<String>,
        raw_yaml: &str,
        steps: Vec<FlowStep>,
    ) -> u32 {
        let version = self
            .flow_apply_version(
                id,
                name,
                raw_yaml,
                steps,
                NewVersionMeta {
                    status: VersionStatus::Live,
                    origin: VersionOrigin::Human,
                    note: None,
                },
            )
            .expect("registering a flow can never fail the way a rewrite proposal can");
        if let Some(flow) = self.flows.get_mut(id) {
            flow.vendor = vendor;
        }
        version
    }

    /// Store a new version of flow `id`. Only when `status` is `Live` does it
    /// overwrite the flow's denormalized `steps`/`raw_yaml`/`live_version` (and
    /// flip any prior `Live` version to `Superseded`) — a `Pending` draft is
    /// stored but never touches what `flow_start`/`flow_current_prompt`/
    /// `flow_advance` serve. This is the single mechanism behind both
    /// `register_flow` (always Live) and a proposed rewrite (Live by default,
    /// Pending with `--draft`).
    ///
    /// A `Pending` version for an id that doesn't exist yet is rejected — a
    /// rewrite can only revise a flow that's already registered, never invent
    /// one.
    pub fn flow_apply_version(
        &mut self,
        id: &str,
        name: &str,
        raw_yaml: &str,
        steps: Vec<FlowStep>,
        meta: NewVersionMeta,
    ) -> Result<u32, String> {
        let NewVersionMeta {
            status,
            origin,
            note,
        } = meta;
        if status != VersionStatus::Live && !self.flows.contains_key(id) {
            return Err(format!(
                "flow {} not found; a draft can only revise an existing flow",
                id
            ));
        }
        let now = now_secs();
        let flow = self
            .flows
            .entry(id.to_string())
            .or_insert_with(|| RegisteredFlow {
                id: id.to_string(),
                name: name.to_string(),
                steps: Vec::new(),
                description: String::new(),
                tags: Vec::new(),
                vendor: None,
                triggers: Vec::new(),
                last_push_sha: None,
                raw_yaml: String::new(),
                live_version: 0,
                versions: Vec::new(),
                created_at: now,
                updated_at: now,
            });
        let version = flow.versions.iter().map(|v| v.version).max().unwrap_or(0) + 1;
        flow.versions.push(FlowVersion {
            version,
            raw_yaml: raw_yaml.to_string(),
            steps,
            status,
            created_at: now,
            origin,
            note,
        });
        if status == VersionStatus::Live {
            // Reuse flow_set_live's flip-old-Live-to-Superseded-and-refresh
            // logic rather than duplicating it here — it's safe to call even
            // though `version` was just pushed as Live: the flip loop there
            // supersedes every Live version unconditionally (this one
            // included) and then explicitly re-sets the target back to Live,
            // so a target that's already Live is a net no-op.
            self.flow_set_live(id, version)?;
            if let Some(flow) = self.flows.get_mut(id) {
                flow.name = name.to_string();
            }
        }
        Ok(version)
    }

    /// Flip version `version` of flow `id` to `Live`, refreshing the flow's
    /// denormalized fields from it. Shared primitive behind promote/rollback —
    /// they differ only in which source status they accept.
    fn flow_set_live(&mut self, id: &str, version: u32) -> Result<String, String> {
        let flow = self
            .flows
            .get_mut(id)
            .ok_or_else(|| format!("flow {} not found", id))?;
        let Some(target) = flow.versions.iter().find(|v| v.version == version).cloned() else {
            return Err(format!("flow {} has no version {}", id, version));
        };
        for v in flow.versions.iter_mut() {
            if v.status == VersionStatus::Live {
                v.status = VersionStatus::Superseded;
            }
        }
        if let Some(v) = flow.versions.iter_mut().find(|v| v.version == version) {
            v.status = VersionStatus::Live;
        }
        // Name isn't versioned — only content is. Promote/rollback change which
        // version's steps/YAML are served; the flow's display name is unaffected.
        flow.steps = target.steps;
        flow.raw_yaml = target.raw_yaml;
        flow.live_version = version;
        flow.updated_at = now_secs();
        Ok(format!("flow {} version {} is now live", id, version))
    }

    /// Promote a pending draft to live. Rejects anything not currently
    /// `Pending` so an already-live or superseded version can't be
    /// "re-approved" by mistake.
    pub fn flow_promote(&mut self, id: &str, version: u32) -> Result<String, String> {
        let flow = self
            .flows
            .get(id)
            .ok_or_else(|| format!("flow {} not found", id))?;
        let Some(target) = flow.versions.iter().find(|v| v.version == version) else {
            return Err(format!("flow {} has no version {}", id, version));
        };
        if target.status != VersionStatus::Pending {
            return Err(format!(
                "flow {} version {} is not pending (status: {:?})",
                id, version, target.status
            ));
        }
        self.flow_set_live(id, version)
    }

    /// Reactivate a previously-live version. Rejects `Pending` (point at
    /// `flow_promote` instead); rolling back to the version that's already
    /// live is a harmless no-op.
    pub fn flow_rollback(&mut self, id: &str, version: u32) -> Result<String, String> {
        let flow = self
            .flows
            .get(id)
            .ok_or_else(|| format!("flow {} not found", id))?;
        let Some(target) = flow.versions.iter().find(|v| v.version == version) else {
            return Err(format!("flow {} has no version {}", id, version));
        };
        match target.status {
            VersionStatus::Pending => Err(format!(
                "flow {} version {} is pending, not previously live — use `flow approve` instead",
                id, version
            )),
            VersionStatus::Live => Ok(format!("flow {} version {} is already live", id, version)),
            VersionStatus::Superseded => self.flow_set_live(id, version),
        }
    }

    pub fn flow_versions_list(&self, id: &str) -> Option<&[FlowVersion]> {
        self.flows.get(id).map(|f| f.versions.as_slice())
    }

    pub fn flow_start(&mut self, flow_id: &str) -> Result<String, String> {
        self.flow_start_with_options(flow_id, StartOptions::default())
    }

    /// Start a flow in response to one of the observables the Actions-shaped
    /// surface names.  An untriggered legacy flow remains manually startable;
    /// a flow that declares `on:` must name this event.
    pub fn flow_start_for_trigger(
        &mut self,
        flow_id: &str,
        trigger: crate::types::FlowTrigger,
    ) -> Result<String, String> {
        self.flow_start_for_trigger_with_options(flow_id, trigger, StartOptions::default())
    }

    pub fn flow_start_for_trigger_with_options(
        &mut self,
        flow_id: &str,
        trigger: crate::types::FlowTrigger,
        opts: StartOptions,
    ) -> Result<String, String> {
        let flow = self
            .flows
            .get(flow_id)
            .ok_or_else(|| format!("flow {} not found", flow_id))?;
        if !flow.triggers.is_empty() && !flow.triggers.contains(&trigger) {
            return Err(format!("flow {flow_id} does not declare on: {trigger:?}"));
        }
        self.flow_start_with_options(flow_id, opts)
    }

    /// As [`flow_start_for_trigger`], with the branch SHA observed for a push.
    /// A repeated SHA is intentionally a no-op rather than another run.
    pub fn flow_start_for_observed_trigger(
        &mut self,
        flow_id: &str,
        trigger: crate::types::FlowTrigger,
        push_sha: Option<&str>,
    ) -> Result<String, String> {
        if trigger == crate::types::FlowTrigger::Push {
            let sha = push_sha.ok_or_else(|| "push trigger requires a branch SHA".to_string())?;
            if self
                .flows
                .get(flow_id)
                .and_then(|flow| flow.last_push_sha.as_deref())
                == Some(sha)
            {
                return Err(format!("flow {flow_id} already observed push SHA {sha}"));
            }
            let execution = self.flow_start_for_trigger(flow_id, trigger)?;
            self.flows
                .get_mut(flow_id)
                .expect("flow existed while starting")
                .last_push_sha = Some(sha.to_string());
            Ok(execution)
        } else {
            self.flow_start_for_trigger(flow_id, trigger)
        }
    }

    /// Keep parsed triggers beside the live steps rather than trusting callers
    /// to re-parse the raw YAML every time an observable arrives.
    pub fn flow_set_triggers(
        &mut self,
        flow_id: &str,
        triggers: Vec<crate::types::FlowTrigger>,
    ) -> Result<(), String> {
        let flow = self
            .flows
            .get_mut(flow_id)
            .ok_or_else(|| format!("flow {} not found", flow_id))?;
        flow.triggers = triggers;
        Ok(())
    }

    pub fn flow_start_with_options(
        &mut self,
        flow_id: &str,
        opts: StartOptions,
    ) -> Result<String, String> {
        let flow = self
            .flows
            .get(flow_id)
            .ok_or_else(|| format!("flow {} not found", flow_id))?;
        let start_step_id = if flow.is_scheduled() {
            // For a scheduled flow, find the first wave of ready steps (those
            // with no `needs:` dependencies) and set the first one as
            // `current_step`. `flow_advance_on` will walk to the next ready
            // step after each one completes, using `ready_among` from the
            // shared DAG engine.
            let needs: HashMap<String, Vec<String>> = flow
                .steps
                .iter()
                .map(|s| (s.id.clone(), s.needs.clone()))
                .collect();
            let ready = crate::dag::ready_among(&needs, &HashSet::new());
            ready.into_iter().next().ok_or_else(|| {
                format!(
                    "flow {} is a scheduled flow but no step is ready \
                     (all steps have unmet needs)",
                    flow_id
                )
            })?
        } else {
            flow.steps
                .first()
                .ok_or_else(|| format!("flow {} has no steps", flow_id))?
                .id
                .clone()
        };
        // A millisecond stamp alone collides: starting several executions in the
        // same millisecond — routine when a batch of features begins together —
        // produced one id, so each insert silently overwrote the last. Suffix
        // until the id is free.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let mut exec_id = format!("{}-{}", flow_id, stamp);
        let mut suffix = 1;
        while self.flow_executions.contains_key(&exec_id) {
            exec_id = format!("{}-{}-{}", flow_id, stamp, suffix);
            suffix += 1;
        }
        self.flow_executions.insert(
            exec_id.clone(),
            FlowExecution {
                flow_id: flow_id.to_string(),
                state: crate::types::FlowState {
                    current_step: start_step_id,
                    variables: HashMap::new(),
                    executed: Vec::new(),
                    done: false,
                },
                feedback: None,
                budget: opts.budget,
                spend: Spend::default(),
                spin_check: opts.spin_check,
                halted: None,
                apply_to: opts.apply_to,
                apply_var: opts.apply_var,
                apply_draft: opts.apply_draft,
            },
        );
        Ok(exec_id)
    }

    /// Record (overwriting any prior verdict) whether a human judges this
    /// execution to have succeeded. Deliberately not gated on `state.done` — a
    /// human watching the real world can flag a stalled or incomplete run too.
    pub fn flow_record_feedback(
        &mut self,
        exec_id: &str,
        outcome: FeedbackOutcome,
        note: &str,
        recorded_by: Option<&str>,
    ) -> Result<String, String> {
        let exec = self
            .flow_executions
            .get_mut(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        exec.feedback = Some(HumanFeedback {
            outcome,
            note: note.to_string(),
            recorded_at: now_secs(),
            recorded_by: recorded_by.map(|s| s.to_string()),
        });
        Ok(format!("feedback recorded for {}", exec_id))
    }

    /// Executions of `flow_id` that carry feedback, oldest first.
    pub fn flow_feedback_for(&self, flow_id: &str) -> Vec<(&String, &FlowExecution)> {
        let mut v: Vec<(&String, &FlowExecution)> = self
            .flow_executions
            .iter()
            .filter(|(_, e)| e.flow_id == flow_id && e.feedback.is_some())
            .collect();
        v.sort_by_key(|(_, e)| e.feedback.as_ref().map(|f| f.recorded_at).unwrap_or(0));
        v
    }

    /// Whether the root execution's budget (if any) still has headroom.
    /// Nested executions are charged against their root, so this is always
    /// checked against `root_exec_id`, never the (possibly nested) execution
    /// actually about to make a vendor call.
    pub fn flow_check_budget(&self, root_exec_id: &str) -> Result<(), String> {
        let Some(exec) = self.flow_executions.get(root_exec_id) else {
            return Err(format!("execution {} not found", root_exec_id));
        };
        let Some(budget) = exec.budget else {
            return Ok(());
        };
        if let Some(max_tokens) = budget.max_tokens {
            if exec.spend.tokens >= max_tokens {
                return Err(format!(
                    "budget exhausted: {} of {} tokens used",
                    exec.spend.tokens, max_tokens
                ));
            }
        }
        if let Some(max_usd) = budget.max_usd {
            if exec.spend.usd >= max_usd {
                return Err(format!(
                    "budget exhausted: ${:.4} of ${:.4} used",
                    exec.spend.usd, max_usd
                ));
            }
        }
        Ok(())
    }

    pub fn flow_record_spend(&mut self, root_exec_id: &str, delta: Spend) {
        if let Some(exec) = self.flow_executions.get_mut(root_exec_id) {
            exec.spend.tokens += delta.tokens;
            exec.spend.usd += delta.usd;
        }
    }

    pub fn flow_set_halted(&mut self, exec_id: &str, reason: HaltReason) {
        if let Some(exec) = self.flow_executions.get_mut(exec_id) {
            exec.halted = Some(reason);
        }
    }

    pub fn flow_current_prompt(&self, exec_id: &str) -> Result<String, String> {
        let exec = self
            .flow_executions
            .get(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        let flow = self
            .flows
            .get(&exec.flow_id)
            .ok_or_else(|| format!("flow {} not found", exec.flow_id))?;
        let step = flow
            .steps
            .iter()
            .find(|s| s.id == exec.state.current_step)
            .ok_or_else(|| {
                format!(
                    "step {} not found in flow {}",
                    exec.state.current_step, exec.flow_id
                )
            })?;

        let mut prompt = step.prompt.clone();
        for (name, value) in &exec.state.variables {
            let placeholder = format!("${{{}}}", name);
            prompt = prompt.replace(&placeholder, value);
        }
        Ok(prompt)
    }

    pub fn flow_advance(
        &mut self,
        exec_id: &str,
        response: &str,
    ) -> Result<Option<String>, String> {
        self.flow_advance_on(exec_id, response, None, 0)
    }

    /// [`flow_advance`](Self::flow_advance) with the two facts the record keeps
    /// about *where* and *when* a step ran.
    ///
    /// Split rather than added to the original signature because every caller
    /// that has neither — the tests, and `workctl` until a node has an
    /// identity (`node-identity`, E4) — should not have to pass two `None`s to
    /// say so. `node` is the host that produced the reply; `now` is unix
    /// seconds, and `0` means "not kept", which reads back as `None` rather
    /// than as the epoch.
    pub fn flow_advance_on(
        &mut self,
        exec_id: &str,
        response: &str,
        node: Option<&str>,
        now: u64,
    ) -> Result<Option<String>, String> {
        let exec = self
            .flow_executions
            .get_mut(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        if exec.state.done {
            return Err("flow already done".to_string());
        }
        // Without this, a manual `workctl flow advance` bypasses a halt
        // entirely: the automated flow_engine loop checks `halted` before
        // continuing, but nothing stopped a human or script from feeding a
        // response straight into an over-budget or judged-stalled execution.
        if let Some(reason) = &exec.halted {
            return Err(format!("flow halted ({:?}); cannot advance", reason));
        }

        let flow = self
            .flows
            .get(&exec.flow_id)
            .ok_or_else(|| format!("flow {} not found", exec.flow_id))?;
        let step = flow
            .steps
            .iter()
            .find(|s| s.id == exec.state.current_step)
            .ok_or_else(|| format!("step {} not found", exec.state.current_step))?;

        let parsed: Option<serde_json::Value> = match step.expect {
            crate::types::FlowExpect::Json => Some(
                serde_json::from_str(response).map_err(|e| format!("JSON parse error: {}", e))?,
            ),
            crate::types::FlowExpect::Text => None,
        };

        // Capture output variable
        let mut variables = Vec::new();
        if let Some(ref output_name) = step.output {
            let value = if let Some(ref json) = parsed {
                json.as_str().map(|s| s.to_string()).unwrap_or_else(|| {
                    serde_json::to_string(json).unwrap_or_else(|_| response.to_string())
                })
            } else {
                response.to_string()
            };
            exec.state
                .variables
                .insert(output_name.clone(), value.clone());
            variables.push(crate::types::FlowVariable {
                name: output_name.clone(),
                value,
            });
        }

        // The object routing reads. A prompt step's outcome *is* its parsed
        // reply, which is what keeps today's branches meaning exactly what
        // they meant before outcomes existed; a text step gets the `{text}`
        // shape the DSL document specifies, which is the first time a text
        // step has been routable by anything but `default` at all.
        //
        // A run step is the one case where the two levels come apart: its
        // reply is the outcome object the executor produced, so the conclusion
        // is the exit status recorded inside it and not the fact that a reply
        // arrived at all. See `StepOutcome::run`.
        let outcome = match (step.kind(), parsed.as_ref()) {
            (crate::types::StepKind::Run, Some(json)) => {
                crate::types::StepOutcome::run(json.clone())
            }
            (_, Some(json)) => crate::types::StepOutcome::success(json.clone()),
            (_, None) => crate::types::StepOutcome::text(response),
        };

        // A step became current when the step before it finished, so that is
        // its start — exactly true for a routed flow, and `None` for the first
        // step of an execution, whose start nothing observed.
        let started_at = exec.state.executed.last().and_then(|e| e.finished_at);

        // Record execution. Truncated for persistence, not for use: the
        // untruncated value was already captured into `exec.state.variables`
        // above, for anything that interpolates it into a later prompt.
        exec.state.executed.push(crate::types::FlowExecutedStep {
            step_id: step.id.clone(),
            response: truncate_chars(response, MAX_PERSISTED_STEP_RESPONSE_CHARS),
            parsed: parsed
                .as_ref()
                .map(|v| truncate_chars(&v.to_string(), MAX_PERSISTED_STEP_RESPONSE_CHARS)),
            variables,
            status: crate::types::StepStatus::Completed,
            conclusion: outcome.conclusion.clone(),
            started_at,
            finished_at: (now > 0).then_some(now),
            node: node.map(|n| n.to_string()),
        });

        // Route to next step. Scheduled and routed flows dispatch
        // differently: a scheduled flow uses the DAG scheduler (needs graph +
        // `ready_among`); a routed flow follows `branches`/`default` via
        // `route_skipping`.
        let result = if flow.is_scheduled() {
            Self::advance_scheduled(&mut exec.state, &flow.steps, &outcome, node, now)
        } else {
            // `default` is the fallthrough for a routed step whose branches
            // all declined; a text step has no value to compare and so takes
            // `default`, then its first branch, as it always has.
            let next_id = if parsed.is_some() {
                crate::dag::evaluate_branches_on_outcome(&outcome, &step.branches)
                    .or_else(|| step.default.as_ref().cloned())
            } else {
                step.default
                    .as_ref()
                    .cloned()
                    .or_else(|| step.branches.first().map(|b| b.goto.clone()))
            };

            let flow_steps = flow.steps.clone();
            Self::route_skipping(&mut exec.state, &flow_steps, next_id, &outcome, node, now)
        };
        Ok(result)
    }

    /// After recording a scheduled step's result, find the next ready step
    /// in the DAG. Steps are ready when all their `needs:` are satisfied by
    /// the `executed` record. When multiple steps are ready, the first
    /// (alphabetically) is returned as `current_step`; the caller's loop
    /// will reach the others via subsequent `flow_advance_on` calls. When
    /// no steps remain, `state.done` is set and `None` is returned.
    fn advance_scheduled(
        state: &mut crate::types::FlowState,
        steps: &[crate::types::FlowStep],
        upstream: &crate::types::StepOutcome,
        node: Option<&str>,
        now: u64,
    ) -> Option<String> {
        let executed_set: HashSet<String> =
            state.executed.iter().map(|e| e.step_id.clone()).collect();
        let needs: HashMap<String, Vec<String>> = steps
            .iter()
            .map(|s| (s.id.clone(), s.needs.clone()))
            .collect();
        let ready = crate::dag::ready_among(&needs, &executed_set);

        // Walk ready steps, skipping any whose `if:` condition is false.
        for step_id in &ready {
            let step = match steps.iter().find(|s| s.id == *step_id) {
                Some(s) => s,
                None => continue,
            };
            if let Some(ref cond) = step.if_condition {
                if !crate::conditions::evaluate_condition_on_outcome(cond, upstream) {
                    state.executed.push(crate::types::FlowExecutedStep {
                        step_id: step.id.clone(),
                        response: String::new(),
                        parsed: None,
                        variables: Vec::new(),
                        status: crate::types::StepStatus::Completed,
                        conclusion: crate::types::StepConclusion::Skipped,
                        started_at: None,
                        finished_at: (now > 0).then_some(now),
                        node: node.map(|n| n.to_string()),
                    });
                    continue;
                }
            }
            state.current_step = step.id.clone();
            return Some(state.current_step.clone());
        }

        state.done = true;
        None
    }

    /// Land on the next step that actually runs, recording every `if:`-false
    /// step it passes as [`StepConclusion::Skipped`].
    ///
    /// A skipped step is *recorded and not run*, which is the distinction the
    /// Actions idiom rests on: `if: failure()` triage that never fires still
    /// has to be visible in the record, or "nothing ran" and "the guard was
    /// false" look the same afterwards.
    ///
    /// The successor of a skipped step is its `default`, and failing that the
    /// step written after it — never its branches, which describe routing on
    /// an outcome it never produced. That is the same rule as "a routed flow
    /// is the scheduled flow where every step needs the one before it", read
    /// for the case where the step is not there.
    ///
    /// The skipped steps are evaluated against the outcome of the last step
    /// that *ran*, not against each other: `if:` is a condition over the
    /// upstream outcome, and a skip produces none.
    fn route_skipping(
        state: &mut crate::types::FlowState,
        steps: &[crate::types::FlowStep],
        first: Option<String>,
        upstream: &crate::types::StepOutcome,
        node: Option<&str>,
        now: u64,
    ) -> Option<String> {
        let mut next_id = first;
        // Bounded by the step count: every iteration consumes one step by
        // skipping it, and a `default` that points backwards would otherwise
        // spin here forever rather than in the engine above.
        for _ in 0..=steps.len() {
            let next = match next_id {
                Some(n) => n,
                None => break,
            };
            let (idx, step) = match steps.iter().enumerate().find(|(_, s)| s.id == next) {
                Some(found) => found,
                // A `goto` off the end of the flow ends the execution, which
                // is what it has always meant.
                None => break,
            };
            let runs = match &step.if_condition {
                None => true,
                Some(cond) => crate::conditions::evaluate_condition_on_outcome(cond, upstream),
            };
            if runs {
                state.current_step = step.id.clone();
                return Some(state.current_step.clone());
            }
            state.executed.push(crate::types::FlowExecutedStep {
                step_id: step.id.clone(),
                response: String::new(),
                parsed: None,
                variables: Vec::new(),
                status: crate::types::StepStatus::Completed,
                conclusion: crate::types::StepConclusion::Skipped,
                started_at: None,
                finished_at: (now > 0).then_some(now),
                node: node.map(|n| n.to_string()),
            });
            next_id = step
                .default
                .clone()
                .or_else(|| steps.get(idx + 1).map(|s| s.id.clone()));
        }
        state.done = true;
        None
    }

    pub fn flow_list_executions(
        &self,
        flow_id: &str,
    ) -> Vec<(&String, &crate::types::FlowExecution)> {
        self.flow_executions
            .iter()
            .filter(|(_, exec)| exec.flow_id == flow_id)
            .collect()
    }

    pub fn flows_list(&self) -> Vec<&crate::types::RegisteredFlow> {
        self.flows.values().collect()
    }

    pub fn flow_get(&self, flow_id: &str) -> Option<&crate::types::RegisteredFlow> {
        self.flows.get(flow_id)
    }

    /// Registered flow ids referenced via `@skill:<id>` anywhere in `prompt`.
    ///
    /// Pure lookup only — actually running a referenced flow means spawning a
    /// vendor, which is I/O and so lives in `workctl`'s flow_engine, not here
    /// (forge-core stays zero-I/O). This just tells the caller which ids to
    /// resolve.
    ///
    /// Tokenizes the text after each `@skill:` (taking the maximal run of
    /// alphanumeric/`-`/`_` characters as the id) rather than checking
    /// `prompt.contains("@skill:<id>")` per registered id — the substring
    /// form is a real bug for ids sharing a prefix (`review` vs
    /// `review-v2`): `@skill:review-v2` also contains `@skill:review`, so
    /// both would match and the shorter id's output would get spliced into
    /// the middle of the longer id's token.
    pub fn referenced_flow_ids(&self, prompt: &str) -> Vec<String> {
        const PREFIX: &str = "@skill:";
        let mut ids = Vec::new();
        let mut rest = prompt;
        while let Some(pos) = rest.find(PREFIX) {
            let after = &rest[pos + PREFIX.len()..];
            let end = after
                .find(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(after.len());
            let id = &after[..end];
            if !id.is_empty()
                && self.flows.contains_key(id)
                && !ids.iter().any(|i: &String| i == id)
            {
                ids.push(id.to_string());
            }
            rest = &after[end..];
        }
        ids
    }

    // --- Agent vendors ---

    pub fn vendor_register(
        &mut self,
        id: &str,
        binary: &str,
        args: Vec<String>,
        prompt_delivery: PromptDelivery,
        output: VendorOutput,
        error_field: Option<String>,
    ) -> Result<String, String> {
        if self.vendors.contains_key(id) {
            return Err(format!("vendor {} already exists", id));
        }
        if prompt_delivery == PromptDelivery::Arg && !args.iter().any(|a| a.contains("{prompt}")) {
            return Err(
                "arg delivery needs a {prompt} placeholder in --args (or use --prompt-via stdin)"
                    .to_string(),
            );
        }
        let now = now_secs();
        self.vendors.insert(
            id.to_string(),
            RegisteredVendor {
                id: id.to_string(),
                binary: binary.to_string(),
                args,
                prompt_delivery,
                output,
                error_field,
                usage_tokens_field: None,
                usage_cost_field: None,
                created_at: now,
                updated_at: now,
            },
        );
        Ok(format!("vendor {} registered", id))
    }

    /// Set which top-level JSON fields (if any) report token/cost usage, so
    /// `flow_check_budget`/`flow_record_spend` can track spend for this
    /// vendor. Separate from `vendor_register` so existing registrations
    /// (including every built-in preset) don't need to change shape.
    pub fn vendor_set_usage_fields(
        &mut self,
        id: &str,
        tokens_field: Option<String>,
        cost_field: Option<String>,
    ) -> Result<String, String> {
        let vendor = self
            .vendors
            .get_mut(id)
            .ok_or_else(|| format!("vendor {} not found", id))?;
        vendor.usage_tokens_field = tokens_field;
        vendor.usage_cost_field = cost_field;
        vendor.updated_at = now_secs();
        Ok(format!("vendor {} usage fields updated", id))
    }

    pub fn vendor_get(&self, id: &str) -> Option<&RegisteredVendor> {
        self.vendors.get(id)
    }

    pub fn vendor_list(&self) -> Vec<&RegisteredVendor> {
        let mut v: Vec<&RegisteredVendor> = self.vendors.values().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    pub fn vendor_delete(&mut self, id: &str) -> Result<String, String> {
        if self.vendors.remove(id).is_some() {
            Ok(format!("vendor {} deleted", id))
        } else {
            Err(format!("vendor {} not found", id))
        }
    }

    // --- Audit (pure, no I/O) ---

    pub fn audit_features_pure(&self) -> Vec<String> {
        dag::audit_features(&self.features, &self.groups)
    }

    pub fn audit_groups(&self) -> Vec<String> {
        dag::audit_groups(&self.features, &self.groups)
    }

    pub fn audit_gates(&self) -> Vec<String> {
        dag::audit_gates(&self.features)
    }
}

// --- Tests ---

#[cfg(test)]
#[cfg(test)]
mod tests {
    include!("db_tests/flow.rs");
    include!("db_tests/versions.rs");
}
