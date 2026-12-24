//! `rustc-cache-warm-from-landed-candidate`: a landed candidate's build fills
//! the trunk-only store, and no other build does. Real git repositories, real
//! rustc and cargo runs through the wrapper, and the program a runner calls.
//!
//! What is not proven here: a job that writes the store's files with its own
//! hands, and not through the wrapper. That is the job's read-only mount.

mod common;

use common::{
    clean, keys_of, rustc, scratch, snapshot, wrapper, write, Scratch, COMMIT, READ_ONLY, STORE,
};
use forge_rustc_cache::live_refs::{free_by_reference, LiveCommits, LiveRefsRefused};
use forge_rustc_cache::warm::{self, Outcome, WarmRefused, Warmed};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(at: &Path, args: &[&str]) -> String {
    let out = clean(&mut Command::new("git"))
        .arg("-C")
        .arg(at)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A forge: a bare repository whose `main` is trunk, a trunk-only store bound
/// to it, and a folder of jobs.
struct Forge {
    dir: Scratch,
    repo: PathBuf,
    store: PathBuf,
}

struct Job {
    id: String,
    commit: String,
    tree: PathBuf,
    store: PathBuf,
}

impl Forge {
    fn new(name: &str) -> Forge {
        let dir = scratch(name);
        let repo = dir.0.join("forge.git");
        let store = dir.0.join("shared");
        git(
            &dir.0,
            &["init", "-q", "--bare", "-b", "main", repo.to_str().unwrap()],
        );
        let f = Forge { dir, repo, store };
        let first = f.commit("first", None, "base", "pub fn base() -> u32 { 1 }\n");
        f.land(&first);
        warm::make_trunk_only(&f.store, &f.repo, "refs/heads/main").unwrap();
        f
    }

    /// Commit `src/<krate>.rs` on top of `parent` in a new checkout, and push
    /// it to a branch of the same name.
    fn commit(&self, name: &str, parent: Option<&str>, krate: &str, text: &str) -> String {
        let tree = self.dir.0.join("trees").join(name);
        std::fs::create_dir_all(&tree).unwrap();
        let repo = self.repo.to_str().unwrap();
        git(&tree, &["init", "-q", "-b", "work"]);
        if let Some(p) = parent {
            git(&tree, &["fetch", "-q", repo, p]);
            git(&tree, &["reset", "-q", "--hard", p]);
        }
        write(&tree.join(format!("src/{krate}.rs")), text);
        git(&tree, &["add", "-A"]);
        git(&tree, &["commit", "-q", "-m", name]);
        git(
            &tree,
            &["push", "-q", repo, &format!("work:refs/heads/{name}")],
        );
        git(&tree, &["rev-parse", "HEAD"])
    }

    fn land(&self, commit: &str) {
        git(&self.repo, &["update-ref", "refs/heads/main", commit]);
    }

    fn open(&self, name: &str) -> Job {
        let tree = self.dir.0.join("trees").join(name);
        let store = self.dir.0.join(format!("job-{name}"));
        let commit = warm::open_build(&self.store, name, &tree, &store).unwrap();
        Job {
            id: name.into(),
            commit,
            tree,
            store,
        }
    }

    /// What the job does: one rustc run, with the shared store read-only and
    /// the job's own store to write.
    fn compile(&self, job: &Job, krate: &str) -> String {
        rustc(
            &job.tree,
            krate,
            &self.dir.0.join(format!("out-{}", job.id)),
            &[
                (STORE, job.store.to_str().unwrap()),
                (READ_ONLY, self.store.to_str().unwrap()),
                (COMMIT, &job.commit),
            ],
        )
    }

    fn close(&self, job: &Job, outcome: Outcome) {
        warm::close_build(&self.store, &job.id, outcome).unwrap();
    }

    fn warm(&self, job: &Job) -> Result<Warmed, WarmRefused> {
        warm::warm(&self.store, &job.id)
    }

    fn entries(&self) -> usize {
        forge_rustc_cache::evict::entries(&self.store).len()
    }
}

#[test]
fn a_landed_candidate_fills_the_store_and_the_next_ticket_compiles_nothing() {
    let f = Forge::new("warm-landed");
    let first = f.open("first");
    assert_eq!(f.compile(&first, "base"), "miss");
    assert_eq!(f.entries(), 0, "a job's compile reached the shared store");
    f.close(&first, Outcome::Passed);
    let w = f.warm(&first).unwrap();
    assert_eq!((w.added, w.present, w.refused), (1, 0, 0), "{w:?}");

    f.commit("ticket", Some(&first.commit), "extra", "pub fn e() {}\n");
    let before = snapshot(&f.store.join("entries"));
    let ticket = f.open("ticket");
    assert_eq!(f.compile(&ticket, "base"), "hit");
    assert_eq!(f.compile(&ticket, "extra"), "miss");
    assert_eq!(snapshot(&f.store.join("entries")), before);
    // A warm-up repeated, or of a build that restored everything, adds nothing.
    let w = f.warm(&first).unwrap();
    assert_eq!((w.added, w.present), (0, 1), "{w:?}");
}

#[test]
fn a_ticket_that_did_not_land_adds_nothing() {
    let f = Forge::new("warm-ticket");
    let trunk = git(&f.repo, &["rev-parse", "refs/heads/main"]);
    f.commit("ticket", Some(&trunk), "extra", "pub fn e() {}\n");
    let job = f.open("ticket");
    f.compile(&job, "extra");
    assert!(matches!(f.warm(&job), Err(WarmRefused::NotClosed(_))));
    f.close(&job, Outcome::Passed);
    match f.warm(&job) {
        Err(WarmRefused::NotTrunk { built, trunk: t }) => {
            assert_eq!((built, t), (job.commit.clone(), trunk));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(f.entries(), 0);
    // The same build may fill the store once trunk names its commit, and not
    // after trunk has moved on.
    f.land(&job.commit);
    let next = f.commit("next", Some(&job.commit), "more", "pub fn m() {}\n");
    f.land(&next);
    assert!(matches!(f.warm(&job), Err(WarmRefused::NotTrunk { .. })));
    assert_eq!(f.entries(), 0);
    f.land(&job.commit);
    assert_eq!(f.warm(&job).unwrap().added, 1);
}

#[test]
fn a_failed_candidate_adds_nothing_even_when_trunk_names_its_commit() {
    let f = Forge::new("warm-failed");
    let trunk = git(&f.repo, &["rev-parse", "refs/heads/main"]);
    f.commit("bad", Some(&trunk), "extra", "pub fn e() {}\n");
    let job = f.open("bad");
    f.compile(&job, "extra");
    f.close(&job, Outcome::Failed);
    f.land(&job.commit);
    assert!(matches!(f.warm(&job), Err(WarmRefused::DidNotPass(_))));
    // A failed build cannot be closed again as a passed one.
    assert!(matches!(
        warm::close_build(&f.store, "bad", Outcome::Passed),
        Err(WarmRefused::AlreadyClosed(_))
    ));
    assert!(matches!(f.warm(&job), Err(WarmRefused::DidNotPass(_))));
    assert_eq!(f.entries(), 0);
}

/// Everything a ticket's job can write says that it landed: its store, its
/// checkout, and names in the repository that are not trunk.
#[test]
fn a_forged_landing_claim_adds_nothing() {
    let f = Forge::new("warm-forged");
    let trunk = git(&f.repo, &["rev-parse", "refs/heads/main"]);
    f.commit("ticket", Some(&trunk), "extra", "pub fn e() {}\n");
    let job = f.open("ticket");
    f.compile(&job, "extra");

    let forged = format!(
        "{{\"commit\":\"{trunk}\",\"job_store\":\"{}\",\"outcome\":\"passed\",\"uses_recorded\":true}}",
        job.store.display()
    );
    for id in ["ticket", "landed"] {
        write(&job.store.join(format!("builds/{id}.json")), &forged);
    }
    write(&job.store.join(format!("uses/commits/{trunk}")), "");
    git(&job.tree, &["branch", "-f", "main", &job.commit]);
    let repo = f.repo.to_str().unwrap();
    let head = format!("{}:refs/tags/main", job.commit);
    git(&job.tree, &["push", "-q", repo, &head]);
    let head = format!("{}:refs/heads/refs/heads/main", job.commit);
    git(&job.tree, &["push", "-q", repo, &head]);

    f.close(&job, Outcome::Passed);
    assert!(matches!(f.warm(&job), Err(WarmRefused::NotTrunk { .. })));
    assert!(matches!(
        warm::warm(&f.store, "landed"),
        Err(WarmRefused::UnknownBuild(_))
    ));
    for id in ["../job-ticket/builds/landed", "", "a/b"] {
        assert!(matches!(
            warm::warm(&f.store, id),
            Err(WarmRefused::BadArgument(_))
        ));
    }
    assert_eq!(f.entries(), 0);
    // The caller cannot point the store at another branch either.
    assert!(matches!(
        warm::make_trunk_only(&f.store, &f.repo, "refs/heads/ticket"),
        Err(WarmRefused::StoreInUse(_))
    ));
}

/// The wrapper itself refuses to write a trunk-only store. A build script can
/// set the wrapper's environment for its own crate, so real cargo tries that.
#[test]
fn a_build_pointed_at_the_store_by_its_environment_writes_nothing() {
    let f = Forge::new("warm-env");
    let shared = f.store.to_str().unwrap();
    let before = snapshot(&f.store);
    let tree = f.dir.0.join("trees/first");
    let out = f.dir.0.join("out");
    let trunk = git(&f.repo, &["rev-parse", "refs/heads/main"]);
    assert_eq!(
        rustc(&tree, "base", &out, &[(STORE, shared), (COMMIT, &trunk)]),
        "pass store-is-trunk-only"
    );
    assert_eq!(snapshot(&f.store), before);

    let ws = f.dir.0.join("ws");
    write(
        &ws.join("Cargo.toml"),
        "[package]\nname = \"sly\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    );
    write(&ws.join("src/lib.rs"), "pub fn s() {}\n");
    write(
        &ws.join("build.rs"),
        &format!("fn main() {{ println!(\"cargo:rustc-env={STORE}={shared}\"); }}\n"),
    );
    let own = f.dir.0.join("own");
    let done = clean(&mut Command::new("cargo"))
        .args(["build", "-q", "--offline"])
        .current_dir(&ws)
        .env("CARGO_TARGET_DIR", f.dir.0.join("target"))
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC_WRAPPER", wrapper())
        .env(STORE, &own)
        .output()
        .unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    assert!(
        keys_of(&own, "sly").is_empty(),
        "the build script's setting did not reach the wrapper, so this proves nothing"
    );
    assert_eq!(snapshot(&f.store), before);
}

/// A job's store is data the job chose. Only whole, plain entries go in, and
/// none replaces what is there.
#[test]
fn a_job_store_cannot_smuggle_a_file_or_replace_an_entry() {
    let f = Forge::new("warm-hostile");
    let job = f.open("first");
    f.compile(&job, "base");
    let key = keys_of(&job.store, "base").pop_first().unwrap();
    let entry = |store: &Path, k: &str| store.join("entries").join(&k[..2]).join(k);
    let secret = f.dir.0.join("secret");
    write(&secret, "secret");
    let meta = |out: &str| {
        format!("{{\"crate_name\":\"x\",\"outputs\":[\"{out}\"],\"stderr\":\"\",\"stdout\":\"\",\"rustc_version\":\"\"}}")
    };
    let plant = |k: char, out: &str| {
        let d = entry(&job.store, &k.to_string().repeat(64));
        write(&d.join("meta.json"), &meta(out));
        d
    };
    std::os::unix::fs::symlink(&secret, plant('1', "liba.rlib").join("liba.rlib")).unwrap();
    plant('2', "../../../escape");
    plant('3', "missing.rlib");
    write(&entry(&job.store, &"4".repeat(64)).join("meta.json"), "{");
    let real = plant('5', "libr.rlib");
    write(&real.join("libr.rlib"), "r");
    std::fs::rename(&real, job.store.join("moved")).unwrap();
    std::os::unix::fs::symlink(job.store.join("moved"), &real).unwrap();
    f.close(&job, Outcome::Passed);
    let w = f.warm(&job).unwrap();
    assert_eq!((w.added, w.refused), (1, 4), "{w:?}");
    assert_eq!(f.entries(), 1);
    assert!(!f.store.join("escape").exists());

    // The same key again, with other bytes: the first entry stays.
    let lib = |store: &Path| entry(store, &key).join("libbase-1a2b.rlib");
    let kept = std::fs::read(lib(&f.store)).unwrap();
    std::fs::remove_file(lib(&job.store)).unwrap();
    std::fs::write(lib(&job.store), b"forged").unwrap();
    assert_eq!(f.warm(&job).unwrap().added, 0);
    assert_eq!(std::fs::read(lib(&f.store)).unwrap(), kept);
}

#[test]
fn a_checkout_that_is_not_its_commit_cannot_be_opened() {
    let f = Forge::new("warm-dirty");
    let tree = f.dir.0.join("trees/first");
    let open = |id: &str| warm::open_build(&f.store, id, &tree, &f.dir.0.join(id));
    write(&tree.join("src/new.rs"), "pub fn n() {}\n");
    assert!(matches!(open("a"), Err(WarmRefused::DirtyCheckout(_))));
    std::fs::remove_file(tree.join("src/new.rs")).unwrap();
    write(&tree.join("src/base.rs"), "pub fn base() -> u32 { 2 }\n");
    assert!(matches!(open("b"), Err(WarmRefused::DirtyCheckout(_))));
    git(&tree, &["checkout", "-q", "."]);
    open("c").unwrap();
    assert!(matches!(open("c"), Err(WarmRefused::BadArgument(_))));
}

#[test]
fn a_store_that_holds_entries_cannot_become_trunk_only() {
    let f = Forge::new("warm-adopt");
    let old = f.dir.0.join("old");
    let tree = f.dir.0.join("trees/first");
    let env = [(STORE, old.to_str().unwrap())];
    rustc(&tree, "base", &f.dir.0.join("out"), &env);
    assert!(matches!(
        warm::make_trunk_only(&old, &f.repo, "refs/heads/main"),
        Err(WarmRefused::StoreInUse(_))
    ));
    assert!(!warm::is_trunk_only(&old));
}

/// The two features together: a ticket's job holds what it borrowed, and an
/// open build of a live commit stops a pass.
#[test]
fn an_open_build_and_a_borrowed_entry_hold_the_store() {
    let f = Forge::new("warm-free");
    let first = f.open("first");
    f.compile(&first, "base");
    f.close(&first, Outcome::Passed);
    f.warm(&first).unwrap();
    let ticket = f.commit("ticket", Some(&first.commit), "extra", "pub fn e() {}\n");
    let next = f.commit("next", Some(&first.commit), "base", "pub fn base() {}\n");
    f.land(&next);
    let n = f.open("next");
    f.compile(&n, "base");
    f.close(&n, Outcome::Passed);
    f.warm(&n).unwrap();

    let mut live = LiveCommits {
        trunk: next,
        ..LiveCommits::default()
    };
    live.open_tickets.insert(ticket);
    let t = f.open("ticket");
    assert_eq!(f.compile(&t, "base"), "hit");
    assert_eq!(
        free_by_reference(&f.store, &live),
        Err(LiveRefsRefused::UnsettledBuilds(vec!["ticket".into()]))
    );
    f.close(&t, Outcome::Failed);
    let r = free_by_reference(&f.store, &live).unwrap();
    assert_eq!((r.freed, r.live, r.unknown), (0, 2, 0), "{r:?}");
    live.open_tickets.clear();
    assert_eq!(free_by_reference(&f.store, &live).unwrap().freed, 1);
}

/// A job that names no commit gets no entry of a trunk-only store: a use
/// nobody can name would be freed under it.
#[test]
fn a_job_that_names_no_commit_borrows_nothing() {
    let f = Forge::new("warm-unnamed");
    let first = f.open("first");
    f.compile(&first, "base");
    f.close(&first, Outcome::Passed);
    f.warm(&first).unwrap();
    let own = f.dir.0.join("own");
    let mut env = vec![
        (STORE, own.to_str().unwrap()),
        (READ_ONLY, f.store.to_str().unwrap()),
    ];
    let out = f.dir.0.join("out");
    assert_eq!(rustc(&first.tree, "base", &out, &env), "miss");
    std::fs::remove_dir_all(&own).unwrap();
    env.push((COMMIT, &first.commit));
    assert_eq!(rustc(&first.tree, "base", &out, &env), "hit");
}

/// The whole path through the program, as a runner that links nothing calls it.
#[test]
fn the_program_serves_the_whole_path() {
    let f = Forge::new("warm-cli");
    let s = f.dir.0.join("cli-store");
    let (s, repo) = (s.to_str().unwrap(), f.repo.to_str().unwrap());
    let tree = f.dir.0.join("trees/first");
    let job = f.dir.0.join("cli-job");
    let (tree_s, job_s) = (tree.to_str().unwrap(), job.to_str().unwrap());
    let run = |args: &[&str]| {
        let out = clean(Command::new(wrapper()).args(args)).output().unwrap();
        let line = serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap_or_default();
        (out.status.code().unwrap(), line)
    };
    let trunk = ["--repository", repo, "--trunk", "refs/heads/main"];
    assert_eq!(
        run(&[&["make-trunk-only", "--store", s], &trunk[..]].concat()).0,
        0
    );
    let (code, line) = run(&[
        "open-build",
        "--store",
        s,
        "--id",
        "b1",
        "--checkout",
        tree_s,
        "--job-store",
        job_s,
    ]);
    assert_eq!(code, 0);
    let commit = line["commit"].as_str().unwrap();
    let env = [(STORE, job_s), (READ_ONLY, s), (COMMIT, commit)];
    rustc(&tree, "base", &f.dir.0.join("out"), &env);
    assert_eq!(run(&["warm", "--store", s, "--id", "b1"]).0, 3);
    let close = ["close-build", "--store", s, "--id", "b1", "--outcome"];
    assert_eq!(run(&[&close[..], &["landed"]].concat()).0, 2);
    assert_eq!(run(&[&close[..], &["passed"]].concat()).0, 0);
    let (code, line) = run(&["warm", "--store", s, "--id", "b1"]);
    assert_eq!((code, &line["added"]), (0, &1.into()), "{line}");
    let (code, line) = run(&["free", "--store", s, "--trunk", commit]);
    assert_eq!((code, &line["live"]), (0, &1.into()), "{line}");
}
