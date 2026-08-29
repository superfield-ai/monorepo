// --- Completion dates ---

/// Decide which entities belong in the archive, and under which month.
///
/// Only placement is decided here; [`schema::render`] does the placing. The
/// split is what lets the date policy be read on its own — and the date policy
/// is the part with an opinion in it.
fn completion_dates(store: &Path, db: &Database, state: &StoreState) -> schema::CompletedAt {
    let mut dates = schema::CompletedAt::default();
    let mut resolver = Dates::new(store, db.effective_default_branch());

    // Sorted, so that the one trunk scan — if it happens at all — is provoked
    // by the same feature every time and a failed run is reproducible.
    let features: BTreeMap<&String, &Feature> = db.features.iter().collect();
    for (id, feature) in features {
        if !feature.status.is_done() {
            continue;
        }
        // A record whose body was never read is not projected, so it has no
        // path to place and needs no date — and a stub is the one thing that
        // could not supply an honest one, carrying the *month* its path names
        // rather than the instant its file records.
        if state.dormant.features.contains_key(id) {
            continue;
        }
        dates
            .features
            .insert(id.clone(), resolver.resolve(id, feature, state));
    }

    // Said once, after the loop, and only about features that were merged: a
    // date nothing could establish is a date this save is about to invent, and
    // the archived file it writes pins it forever. A silent guess is the one
    // outcome a migration must not have.
    if !resolver.guessed.is_empty() {
        eprintln!(
            "No merge date could be found for {}, so {} being filed under a fallback \
             date — and an archived file keeps the date it was filed under, so this \
             is the date {} will have from now on. Merge dates live in the code \
             repository; run this from inside it, or point --db at the store beside \
             it, if these should be filed under the month they actually shipped in.",
            resolver.guessed.join(", "),
            if resolver.guessed.len() == 1 {
                "it is"
            } else {
                "they are"
            },
            if resolver.guessed.len() == 1 {
                "it"
            } else {
                "they"
            },
        );
    }

    let ids: Vec<&String> = db.groups.keys().collect();
    for id in ids {
        if state.dormant.groups.contains_key(id) {
            continue;
        }
        if let Some(at) = group_completion(db, state, id, &dates) {
            dates.groups.insert(id.clone(), at);
        }
    }
    dates
}

/// When a group finished, or `None` while it has not.
///
/// A group is complete when its own `CompletionRule` says so **and** every
/// feature beneath it is already archived, and it carries the latest of their
/// dates. Both halves are derived from content rather than recorded, which is
/// what makes the move reversible: add a new feature to a "finished" group and
/// the group file comes back out of the archive, which is the honest answer
/// rather than a one-way door.
///
/// A group with no features beneath it at all is never archived. `all children
/// done` is vacuously true of an empty group, and a group created a minute ago
/// filing itself under last month's archive is nobody's idea of correct.
fn group_completion(
    db: &Database,
    state: &StoreState,
    group_id: &str,
    dates: &schema::CompletedAt,
) -> Option<u64> {
    if !dag::group_complete(&db.features, &db.groups, group_id) {
        return None;
    }
    let group = db.groups.get(group_id)?;
    let mut beneath = Beneath::default();
    descendant_features(db, state, group_id, &mut BTreeSet::new(), &mut beneath);
    if beneath.is_empty() {
        return None;
    }
    // A group already in the archive keeps the date it was filed under, for
    // the same reason a feature does: re-deriving it every save would walk the
    // file between months whenever one of its children's dates was itself
    // re-derived. It leaves the archive by ceasing to be complete, which is
    // decided above, and not by being re-dated.
    if let Some(at) = group.archived_at {
        return Some(at);
    }
    let mut latest = beneath.sealed.into_iter().max().unwrap_or(0);
    for feature_id in beneath.features {
        // A child that is not in the archive is a child that is not done, and
        // the group cannot be filed under a date that has not happened. A
        // child that *is* archived but whose body was never read answers with
        // the month from its path, which is the resolution this group's own
        // path has anyway.
        let at = dates
            .features
            .get(&feature_id)
            .copied()
            .or_else(|| db.features.get(&feature_id).and_then(|f| f.archived_at))?;
        latest = latest.max(at);
    }
    Some(latest)
}

/// What lies beneath a group, as far as this load can see it.
#[derive(Default)]
struct Beneath {
    /// The features reachable from it, however deeply nested.
    features: BTreeSet<String>,
    /// The dates of the archived sub-groups whose own contents were never
    /// read. Their features are beneath this group too, but their ids are on
    /// disk rather than in memory, and their group's month is the only thing
    /// the walk can learn about them without opening the archive.
    sealed: Vec<u64>,
}

impl Beneath {
    fn is_empty(&self) -> bool {
        self.features.is_empty() && self.sealed.is_empty()
    }
}

/// Every feature reachable from `group_id`, however deeply nested, plus the
/// dates of the archived sub-groups this load did not read.
///
/// The second half is what keeps a *nested* group archivable. An archived
/// sub-group is a stub with no children, so recursing into it finds nothing:
/// a parent whose every descendant sits behind one would come back empty, be
/// read as "a group with no features beneath it", and stay in the active tree
/// forever even though `dag::group_complete` says it is done. Contributing the
/// sub-group's own month instead is both non-empty and right — a parent is
/// filed under the month its last child finished in, and that child's month is
/// what the sub-group is filed under.
///
/// `seen` is not defensive tidiness: `add_child_group` deliberately does not
/// reject a containment cycle (validation reports one, mutation never
/// refuses), so a cycle is a shape this walk can actually be handed.
fn descendant_features(
    db: &Database,
    state: &StoreState,
    group_id: &str,
    seen: &mut BTreeSet<String>,
    out: &mut Beneath,
) {
    if !seen.insert(group_id.to_string()) {
        return;
    }
    let Some(group) = db.groups.get(group_id) else {
        return;
    };
    for child in &group.children {
        match child {
            GroupChild::Feature(id) => {
                out.features.insert(id.clone());
            }
            GroupChild::Group(id) if state.dormant.groups.contains_key(id) => {
                if let Some(at) = db.groups.get(id).and_then(|g| g.archived_at) {
                    out.sealed.push(at);
                }
            }
            GroupChild::Group(id) => descendant_features(db, state, id, seen, out),
        }
    }
}

/// The completion-date policy, and the cache that keeps it cheap.
///
/// Five sources in descending order of how much they actually know:
///
/// 1. the date the last successful save in this process filed the entity
///    under, and
/// 2. the date the record itself carries — read off its archived file, or
///    brought in by an import. Both say the same thing: **an archived file's
///    date never moves**, or the file would migrate between months on every
///    save and the archive would stop being a record. They are two rungs
///    rather than one because they cover different gaps: the second is what a
///    record that has been read remembers, and the first is what a record
///    archived a moment ago by this same process has not had a chance to be
///    told yet;
/// 3. the merge commit's own date, when the feature carries one;
/// 4. one scan of trunk for the `merge: <id>` subject `merge-feature` writes.
///    Only 4 of this repository's 18 merged features carry a `merge_commit`,
///    but all 18 have that subject on trunk, so this is the source that makes
///    a migration land in the right months rather than all in one;
/// 5. the plan repository's own HEAD date, then the clock.
///
/// The scan runs **at most once per save, and only if something needs it**:
/// zero times in the steady state where nothing newly completed, once for all
/// of them at migration.
struct Dates<'a> {
    store: &'a Path,
    trunk: String,
    /// The `merge: <id>` subjects found on trunk. `None` until the first
    /// feature that needs it forces the scan.
    scanned: Option<BTreeMap<String, u64>>,
    /// The plan repository's HEAD date. The outer `Option` is "not looked up
    /// yet"; the inner is "looked up, and there was none".
    head: Option<Option<u64>>,
    now: u64,
    /// The code repository both git-backed sources are asked. The outer
    /// `Option` is "not worked out yet"; the inner is "worked out, and there
    /// is no code repository to ask". See [`code_repo_for`].
    code_repo: Option<Option<PathBuf>>,
    /// Features that were merged and whose merge date nothing could establish,
    /// so that a run which guessed says so instead of filing them silently.
    guessed: Vec<String>,
}

impl<'a> Dates<'a> {
    fn new(store: &'a Path, trunk: &str) -> Self {
        Dates {
            store,
            trunk: trunk.to_string(),
            scanned: None,
            head: None,
            now: now_secs(),
            code_repo: None,
            guessed: Vec::new(),
        }
    }

    fn resolve(&mut self, id: &str, feature: &Feature, state: &StoreState) -> u64 {
        if let Some(at) = state.completed.features.get(id) {
            return *at;
        }
        if let Some(at) = feature.archived_at {
            return at;
        }
        if let Some(repo) = self.code_repo() {
            if let Some(sha) = &feature.merge_commit {
                if let Some(at) = commit_date(&repo, sha) {
                    return at;
                }
            }
            if let Some(at) = self.trunk_scan().get(id).copied() {
                return at;
            }
        }
        // Nothing that *knows* answered. A merged feature has a real merge
        // date somewhere and we did not find it, so the value about to be
        // written is a guess — and rungs 1 and 2 above will pin it forever
        // from the next save on. Say so. A `wontfix` feature is not in that
        // position: there was never a merge, so a fallback date is the only
        // honest answer there is and announcing it would be noise.
        if feature.status == crate::model::FeatureStatus::Merged {
            self.guessed.push(id.to_string());
        }
        if let Some(at) = self.plan_head() {
            return at;
        }
        self.now
    }

    /// The code repository, worked out once and only when something actually
    /// needs a date out of it.
    fn code_repo(&mut self) -> Option<PathBuf> {
        let store = self.store;
        self.code_repo
            .get_or_insert_with(|| code_repo_for(store))
            .clone()
    }

    fn trunk_scan(&mut self) -> &BTreeMap<String, u64> {
        let repo = self.code_repo().unwrap_or_else(|| PathBuf::from("."));
        self.scanned.get_or_insert_with(|| {
            let mut found = BTreeMap::new();
            let result = git::run(&repo, &["log", "--format=%ct %s", &self.trunk, "--"]);
            if !result.ok {
                // No trunk, no repository, a shallow clone: all of them mean
                // "this source has nothing to say", and the next one answers.
                return found;
            }
            for line in result.stdout.lines() {
                let Some((seconds, subject)) = line.split_once(' ') else {
                    continue;
                };
                let Some(id) = subject.trim().strip_prefix("merge: ") else {
                    continue;
                };
                let Ok(at) = seconds.parse::<u64>() else {
                    continue;
                };
                // git logs newest first, so the first sighting of an id is the
                // most recent merge of it, which is the one that landed.
                found.entry(id.trim().to_string()).or_insert(at);
            }
            found
        })
    }

    fn plan_head(&mut self) -> Option<u64> {
        *self
            .head
            .get_or_insert_with(|| commit_date(self.store, "HEAD"))
    }
}

/// The code repository whose history explains this store's completion dates,
/// or `None` when there is not one to consult.
///
/// Both git-backed date sources — the merge commit a feature carries, and the
/// scan of trunk for the `merge: <id>` subject `merge-feature` writes — are
/// questions about the *code* repository, and this used to answer them with
/// `std::env::current_dir()`. That is right only when forgectl happens to be
/// run from inside the code repo, and `--db` exists precisely so it need not
/// be: the supervisor spawn, a cron run, a CI run and every `--db` hand-off
/// can stand anywhere. Run from an empty directory, both sources fail, and
/// every feature being archived for the first time collapses onto the plan
/// repo's own HEAD date — one fabricated timestamp shared by all of them,
/// indistinguishable in the file and in the `archive/<YYYY>/<MM>` path from a
/// real completion date, and pinned permanently the moment it is written,
/// because the next save reads the date back out of the archived file. A
/// migration of eighteen merged features run from the wrong directory files
/// all eighteen under the wrong month and cannot be repaired by re-running it
/// from the right one.
///
/// So the store is asked first, because the store knows: `<store>` is
/// `<repo>.plan` by [`paths::sibling_plan_path`], and that formula inverts.
/// Both spellings the formula collapses are tried, since `proj` and
/// `proj.git` both yield `proj.plan`.
///
/// The current directory is the fallback rather than the rule, and it is kept
/// because it is the only thing that can answer for a store which is *not* a
/// sibling of anything — `forgectl --db /tmp/scratch.plan import ledger.json` run
/// from inside the code repo, which is exactly how a migration is rehearsed.
/// Its answer is a guess about which repository the caller meant, so it comes
/// second; the sibling is a derivation.
///
/// `None` when neither is a git repository, and the callers treat that as "no
/// git-backed source has anything to say" rather than running `git log` in a
/// directory that is not a repository at all.
fn code_repo_for(store: &Path) -> Option<PathBuf> {
    if let Some(name) = store.file_name().and_then(|n| n.to_str()) {
        if let Some(stem) = name.strip_suffix(".plan").filter(|s| !s.is_empty()) {
            let parent = store.parent().unwrap_or(Path::new(""));
            for candidate in [parent.join(stem), parent.join(format!("{stem}.git"))] {
                if is_git_repo(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    let cwd = std::env::current_dir().ok()?;
    is_git_repo(&cwd).then_some(cwd)
}

/// Whether `dir` exists and git will talk about it.
///
/// The `is_dir` is not redundant: `git -C <missing>` fails with a message
/// about the directory rather than about the repository, and spawning a
/// process to learn what `stat` already knows is a subprocess per candidate on
/// a path that runs during a migration of every archived feature at once.
fn is_git_repo(dir: &Path) -> bool {
    dir.is_dir() && git::run(dir, &["rev-parse", "--git-dir"]).ok
}

/// The committer date of one revision, or `None` if git cannot resolve it.
fn commit_date(dir: &Path, revision: &str) -> Option<u64> {
    let result = git::run(dir, &["log", "-1", "--format=%ct", revision, "--"]);
    if !result.ok {
        return None;
    }
    result.stdout.trim().parse().ok()
}
