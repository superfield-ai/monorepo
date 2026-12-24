//! `rustc-cache-free-by-reference`: an entry no live commit uses is freed, and
//! nothing else is. Every entry here comes from a real rustc run through the
//! wrapper.

mod common;

use common::{clean, keys_of, rustc, scratch, wrapper, write, Scratch, COMMIT, READ_ONLY, STORE};
use forge_rustc_cache::live_refs::{free_by_reference, LiveCommits, LiveRefsRefused};
use forge_rustc_cache::{evict, uses};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TRUNK: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TICKET: &str = "cccccccccccccccccccccccccccccccccccccccc";

struct Fixture {
    dir: Scratch,
    src: PathBuf,
    store: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let dir = scratch(name);
        let src = dir.0.join("tree");
        for k in ["shared", "dropped", "added", "unnamed"] {
            write(
                &src.join(format!("src/{k}.rs")),
                &format!("pub fn {k}() -> u32 {{ 1 }}\n"),
            );
        }
        let store = dir.0.join("store");
        Fixture { src, store, dir }
    }

    fn build(&self, krate: &str, commit: Option<&str>) -> String {
        let mut env = vec![(STORE, self.store.to_str().unwrap())];
        env.extend(commit.map(|c| (COMMIT, c)));
        rustc(&self.src, krate, &self.dir.0.join("out"), &env)
    }

    fn has(&self, krate: &str) -> bool {
        !keys_of(&self.store, krate).is_empty()
    }

    fn meta(&self, krate: &str) -> PathBuf {
        let key = keys_of(&self.store, krate).pop_first().unwrap();
        self.store
            .join("entries")
            .join(&key[..2])
            .join(key)
            .join("meta.json")
    }
}

fn live(trunk: &str) -> LiveCommits {
    LiveCommits {
        trunk: trunk.into(),
        ..LiveCommits::default()
    }
}

#[test]
fn only_an_entry_every_use_of_which_is_dead_is_freed() {
    let f = Fixture::new("free-dead");
    assert_eq!(f.build("shared", Some(OLD)), "miss");
    assert_eq!(f.build("dropped", Some(OLD)), "miss");
    assert_eq!(f.build("shared", Some(TRUNK)), "hit");
    assert_eq!(f.build("added", Some(TRUNK)), "miss");
    assert_eq!(f.build("unnamed", None), "miss");

    let r = free_by_reference(&f.store, &live(TRUNK)).unwrap();
    assert_eq!((r.freed, r.live, r.unknown), (1, 2, 1), "{r:?}");
    assert!(r.freed_bytes > 0);
    assert!(!f.has("dropped"));
    // What stayed still restores, and what went compiles again.
    assert_eq!(f.build("shared", Some(TRUNK)), "hit");
    assert_eq!(f.build("added", Some(TRUNK)), "hit");
    assert_eq!(f.build("unnamed", None), "hit");
    assert_eq!(f.build("dropped", Some(TRUNK)), "miss");
}

#[test]
fn an_open_ticket_and_a_queued_candidate_hold_their_entries() {
    let f = Fixture::new("free-kinds");
    f.build("shared", Some(OLD));
    f.build("dropped", Some(TICKET));
    f.build("added", Some(TRUNK));
    let mut l = live(TRUNK);
    l.open_tickets.insert(TICKET.into());
    l.queued_candidates.insert(OLD.into());
    let r = free_by_reference(&f.store, &l).unwrap();
    assert_eq!((r.freed, r.live), (0, 3));
    l.open_tickets.clear();
    assert_eq!(free_by_reference(&f.store, &l).unwrap().freed, 1);
    assert!(!f.has("dropped") && f.has("shared") && f.has("added"));
}

/// A use the record does not hold: a build that named no commit, and a
/// wrapper that keeps no record and only moves the entry's last-use time.
#[test]
fn an_entry_with_an_unknown_use_is_kept() {
    let f = Fixture::new("free-unknown");
    for k in ["shared", "dropped", "added"] {
        f.build(k, Some(OLD));
    }
    f.build("unnamed", Some(TRUNK));
    assert_eq!(f.build("shared", None), "hit");
    let later = SystemTime::now() + Duration::from_millis(1);
    std::fs::File::open(f.meta("dropped"))
        .unwrap()
        .set_modified(later)
        .unwrap();
    // A recorded use after an unknown one does not make the unknown one known.
    assert_eq!(f.build("dropped", Some(OLD)), "hit");

    let r = free_by_reference(&f.store, &live(TRUNK)).unwrap();
    assert_eq!((r.freed, r.live, r.unknown), (1, 1, 2), "{r:?}");
    assert!(f.has("shared") && f.has("dropped") && !f.has("added"));
}

#[test]
fn an_entry_stored_before_records_existed_is_kept() {
    let f = Fixture::new("free-older-store");
    f.build("shared", None);
    assert!(!f.store.join("uses").exists(), "no commit, so no record");
    f.build("shared", Some(OLD));
    f.build("added", Some(TRUNK));
    let r = free_by_reference(&f.store, &live(TRUNK)).unwrap();
    assert_eq!((r.freed, r.unknown), (0, 1), "{r:?}");
}

#[test]
fn age_frees_nothing_and_the_budget_still_binds() {
    let f = Fixture::new("free-age");
    f.build("shared", Some(TRUNK));
    let key = keys_of(&f.store, "shared").pop_first().unwrap();
    let old = SystemTime::now() - Duration::from_secs(400 * 24 * 3600);
    std::fs::File::open(f.meta("shared"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    uses::record_stored(&f.store, &key, TRUNK, old).unwrap();
    let r = free_by_reference(&f.store, &live(TRUNK)).unwrap();
    assert_eq!((r.freed, r.live, r.unknown), (0, 1, 0), "{r:?}");

    let r = evict::evict(&f.store, 0);
    assert_eq!(r.removed, 1, "the budget removes a live entry too");
    assert!(uses::known_commits(&f.store, &key).is_none());
}

#[test]
fn a_pass_that_cannot_know_every_live_use_frees_nothing() {
    let f = Fixture::new("free-refused");
    f.build("dropped", Some(OLD));
    assert_eq!(
        free_by_reference(&f.store, &live("")),
        Err(LiveRefsRefused::NoTrunkCommit)
    );
    assert_eq!(
        free_by_reference(&f.store, &live("main")),
        Err(LiveRefsRefused::NotACommit("main".into()))
    );
    // Trunk was never built through this store, whatever the caller says.
    let mut l = live(TRUNK);
    l.never_built.insert(TRUNK.into());
    let unrecorded = |c: &str| Err(LiveRefsRefused::UnrecordedCommits(vec![c.into()]));
    assert_eq!(free_by_reference(&f.store, &l), unrecorded(TRUNK));
    f.build("added", Some(TRUNK));
    l = live(TRUNK);
    l.open_tickets.insert(TICKET.into());
    assert_eq!(free_by_reference(&f.store, &l), unrecorded(TICKET));
    assert!(f.has("dropped"), "a refused pass freed an entry");
    // The caller knows this ticket was never built.
    l.never_built.insert(TICKET.into());
    let r = free_by_reference(&f.store, &l).unwrap();
    assert_eq!((r.freed, r.live), (1, 1));
}

/// A malformed commit is no commit: the use is unknown, not recorded under a
/// name nothing can match.
#[test]
fn a_malformed_commit_leaves_the_use_unknown() {
    let f = Fixture::new("free-malformed");
    f.build("dropped", Some("../../escape"));
    f.build("added", Some(TRUNK));
    let r = free_by_reference(&f.store, &live(TRUNK)).unwrap();
    assert_eq!((r.freed, r.live, r.unknown), (0, 1, 1), "{r:?}");
}

/// Builds and passes at the same time. A build whose commit is live never
/// loses an entry it already used, and every build ends with a whole library.
#[test]
fn a_pass_racing_live_builds_takes_nothing_they_used() {
    let f = Fixture::new("free-race");
    f.build("shared", Some(TRUNK));
    f.build("dropped", Some(OLD));
    let env = [(STORE, f.store.to_str().unwrap()), (COMMIT, TRUNK)];
    let freed = std::thread::scope(|s| {
        let builds: Vec<_> = (0..4)
            .map(|t| {
                let (f, env) = (&f, &env);
                s.spawn(move || {
                    let out = f.dir.0.join(format!("out-{t}"));
                    (0..5)
                        .map(|_| rustc(&f.src, "shared", &out, env))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut total = 0;
        while !builds.iter().all(|b| b.is_finished()) {
            total += free_by_reference(&f.store, &live(TRUNK)).unwrap().freed;
        }
        for b in builds {
            assert_eq!(b.join().unwrap(), ["hit"; 5]);
        }
        total
    });
    assert_eq!(freed, 1, "only the dead entry goes");
}

/// The program outside every job, with nothing of the outer build's settings.
fn program(args: &[&str]) -> Output {
    clean(Command::new(wrapper()).args(args)).output().unwrap()
}

/// A ticket's job reads the shared store and cannot write it. Its uses reach
/// the store when its job is over, through the program a runner calls.
#[test]
fn a_job_that_only_reads_the_store_holds_what_it_used() {
    let f = Fixture::new("free-borrowed");
    f.build("shared", Some(OLD));
    f.build("dropped", Some(OLD));
    f.build("added", Some(TRUNK));
    let job = f.dir.0.join("job-store");
    let (store, job) = (f.store.to_str().unwrap(), job.to_str().unwrap());
    let env = [(STORE, job), (READ_ONLY, store), (COMMIT, TICKET)];
    let before = common::snapshot(&f.store);
    assert_eq!(rustc(&f.src, "shared", &f.dir.0.join("out-t"), &env), "hit");
    assert_eq!(common::snapshot(&f.store), before, "a job wrote the store");

    let free = [
        "free", "--store", store, "--trunk", TRUNK, "--ticket", TICKET,
    ];
    let early = program(&free);
    assert_eq!(
        early.status.code(),
        Some(3),
        "freed before the uses were in"
    );
    assert!(String::from_utf8_lossy(&early.stderr).contains(TICKET));

    // Another commit's name on the same job is refused.
    let record = |c| {
        program(&[
            "record-uses",
            "--store",
            store,
            "--job-store",
            job,
            "--commit",
            c,
        ])
    };
    assert_eq!(record(OLD).status.code(), Some(3));
    let done = record(TICKET);
    assert_eq!(done.stdout, b"{\"recorded\":1}\n", "{done:?}");
    let freed = program(&free);
    let line: serde_json::Value = serde_json::from_slice(&freed.stdout).unwrap();
    assert_eq!(
        (&line["freed"], &line["live"], &line["unknown"]),
        (&1.into(), &2.into(), &0.into()),
        "{line}"
    );
    assert!(f.has("shared") && !f.has("dropped"));
    assert_eq!(program(&["free", "--store", store]).status.code(), Some(2));
}
