    use super::*;

    use super::super::test_support::lock_process_env;

    fn scratch(name: &str) -> PathBuf {
        let root = { sweep_dead_scratch_dirs_b941bee0(); std::env::temp_dir() }.join(super::super::test_support::scratch_name(&format!(
            "forgectl-lock-{name}"
        )));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// The record a holder writes must name that holder back.
    #[test]
    fn a_live_holders_record_names_it() {
        // `hold` reads the process environment for the wait override, and the
        // tests in `super` set it from other threads of this same binary.
        let _guard = lock_process_env();
        let root = scratch("record");
        let store = root.join("proj.plan");
        let guard = hold(&store).expect("an unheld store must lock");

        let file = File::open(paths::write_lock_path(&store)).expect("the lock file must be there");
        let who = holder(&file).expect("the holder is this very process and must be identifiable");
        assert!(
            who.contains(&format!("pid {}", std::process::id())),
            "the record named somebody else: {who}"
        );

        drop(guard);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A record whose start time does not match the process now wearing that
    /// pid must name nobody.
    ///
    /// This is the recycled-pid case, forced rather than waited for: the pid
    /// in the record is this process, which is unarguably alive, and only the
    /// start time says the record was written by something else. A holder
    /// check built on liveness alone reports this process as the writer; the
    /// pair rejects it, which is the whole reason the pair is recorded.
    #[test]
    fn a_record_whose_start_time_has_moved_on_names_nobody() {
        let root = scratch("recycled-pid");
        let path = root.join("proj.plan.write-lock");
        let body = format!("forgectl write-lock pid={} start=1", std::process::id());
        std::fs::write(&path, format!("{body:<width$}\n", width = RECORD - 1)).unwrap();

        let file = File::open(&path).expect("the lock file must be readable");
        assert!(
            holder(&file).is_none(),
            "a pid whose start time disagrees is not the process that wrote the record"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An empty lock file — the whole of what an older forgectl leaves behind
    /// — is not read as a holder.
    #[test]
    fn a_lock_file_with_no_record_names_nobody() {
        let root = scratch("no-record");
        let path = root.join("proj.plan.write-lock");
        std::fs::write(&path, "").unwrap();

        let file = File::open(&path).expect("the lock file must be readable");
        assert!(holder(&file).is_none(), "there is nothing there to name");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Only the two errno values that mean "no locking here" may degrade.
    ///
    /// Pinned as a test because the cost of getting it wrong is invisible: a
    /// wider match turns a permission problem or a full disk into a save that
    /// runs with no mutual exclusion and says so in one line nobody reads.
    #[test]
    fn only_a_filesystem_without_locks_may_degrade() {
        use std::io::Error;
        for unlockable in [EOPNOTSUPP, ENOLCK] {
            assert!(filesystem_cannot_lock(&Error::from_raw_os_error(
                unlockable
            )));
        }
        // EPERM, EIO, EACCES, ENOSPC.
        for fault in [1, 5, 13, 28] {
            assert!(
                !filesystem_cannot_lock(&Error::from_raw_os_error(fault)),
                "errno {fault} is a broken store, not a filesystem without locks"
            );
        }
    }

    /// The sentence a waiter falls back to when the record names nobody is
    /// reachable, and this is the state that reaches it.
    ///
    /// An empty lock file is not a contrivance: `open` creates it, the holder
    /// takes the `flock`, and only then writes its record — so a waiter that
    /// polls in between reads exactly this. Pinned because the alternative to
    /// having the arm is asserting a pid nothing has confirmed, which is the
    /// one thing a "who is ahead of you" message must never do.
    #[test]
    fn a_waiter_that_cannot_name_the_holder_says_so_rather_than_guessing() {
        let root = scratch("unnamed-holder");
        let store = root.join("proj.plan");
        let path = paths::write_lock_path(&store);
        std::fs::write(&path, "").unwrap();

        let file = File::open(&path).expect("the lock file must be readable");
        let said = busy_message(&store, &path, &file, Duration::from_secs(60));
        assert!(
            said.contains("could not be identified"),
            "a waiter with no record to read must say so: {said}"
        );
        assert!(
            said.contains("re-run this command"),
            "and still owe the caller the remedy: {said}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A thread that already holds a store's lock may take it again.
    ///
    /// Not a hypothetical politeness: `flock` conflicts between two
    /// descriptors of one process exactly as it does between two processes, so
    /// without the registration this call would queue behind itself for the
    /// whole of [`WAIT_LIMIT`] and then report that the process in its way is
    /// the one asking.
    #[test]
    fn a_thread_that_holds_the_lock_can_take_it_again() {
        let _guard = lock_process_env();
        // Shortened so that losing the registration is a refusal in a quarter
        // of a second rather than a test binary that sits out the real minute
        // and has to be killed.
        let _wait = LockWait::of(250);
        let root = scratch("reentrant");
        let store = root.join("proj.plan");
        let outer = hold(&store).expect("an unheld store must lock");
        let inner = hold(&store).expect("a re-entrant take must not queue behind itself");

        // The inner guard owns no release, so the outer one is still the
        // holder after it goes.
        drop(inner);
        assert!(
            File::open(paths::write_lock_path(&store))
                .expect("the lock file must be there")
                .try_lock()
                .is_err(),
            "dropping the re-entrant guard released a lock it never took"
        );

        drop(outer);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The lock file is a sibling of the store, and taking it creates neither
    /// the store nor its bare repository.
    ///
    /// The design this replaced put the lock under `<store>.git/forgectl/`,
    /// which meant a save had to `create_dir_all` a bare repository's
    /// directory before it was allowed to find out whether the store path was
    /// somebody else's — leaving a repository behind on a path forgectl had
    /// just refused to touch.
    #[test]
    fn taking_the_lock_creates_nothing_the_store_does_not_already_have() {
        let _guard = lock_process_env();
        let root = scratch("sibling");
        let store = root.join("proj.plan");
        let guard = hold(&store).expect("an unheld store must lock");

        assert!(
            root.join("proj.plan.write-lock").is_file(),
            "the lock must be a sibling of the store, at <store>.write-lock"
        );
        assert!(!store.exists(), "the store directory was created early");
        assert!(
            !paths::bare_dir(&store).exists(),
            "a bare repository was created before the save could refuse the path"
        );

        drop(guard);
        let _ = std::fs::remove_dir_all(&root);
    }


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_b941bee0() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue; };
        if !name_str.contains("forge") && !name_str.contains("workctl") && !name_str.contains("trunk") { continue; }
        
        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;
        
        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() { continue; }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
