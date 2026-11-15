//! Subordinate-uid mode probe (feature `fastenv-job-namespace-from-subordinate-uid`).
//!
//! Canonical docs: crates/fastenv/docs/service-seam.md ('same-uid join of a job user namespace,
//! pinned') and docs/engineering-strategy.md section 5 ('FastEnv same-uid job namespace boundary').
//!
//! The one-to-one map makes the invoking uid own the job user namespace, so a same-uid host
//! process can join it. The subordinate-uid mode maps a subordinate range through `newuidmap` and
//! `newgidmap`, so the invoking user does not own the namespace. This module holds only what is
//! provable without those helpers: the probe, the refusal by name, and the argument vectors the
//! helpers are given. The namespace creation that uses them is NOT wired here and is not proven
//! on any host (see service-seam.md).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The launcher flag that selects the mode. The default is the one-to-one map.
pub const FLAG: &str = "--subordinate-uid";

/// Exit status of a refused subordinate-uid request. Distinct from 2 (usage) and 3 (probe).
pub const REFUSED_EXIT: i32 = 4;

/// What the probe looks at, injectable so a test needs no host files.
#[derive(Debug, Clone)]
pub struct Env {
    /// The PATH searched for the helpers.
    pub path: std::ffi::OsString,
    pub subuid: PathBuf,
    pub subgid: PathBuf,
    /// The invoking user's name and numeric uid. An entry matches either.
    pub user: String,
    pub uid: u32,
}

impl Env {
    /// The real host: the process PATH, the host subuid and subgid files, the invoking user.
    pub fn host() -> Env {
        // SAFETY: getuid cannot fail. getpwuid returns a static record or null.
        let uid = unsafe { libc::getuid() };
        let pw = unsafe { libc::getpwuid(uid) };
        let user = if pw.is_null() {
            String::new()
        } else {
            // SAFETY: pw_name is a NUL-terminated string in the static record.
            unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) }
                .to_string_lossy()
                .into_owned()
        };
        let conf = Path::new("/").join("etc");
        Env {
            path: std::env::var_os("PATH").unwrap_or_default(),
            subuid: conf.join("subuid"),
            subgid: conf.join("subgid"),
            user,
            uid,
        }
    }
}

/// One thing the mode needs that the host lacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Missing {
    Helper(&'static str),
    Range(&'static str),
}

/// A subordinate range: first outer id and its length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub start: u32,
    pub count: u32,
}

/// The ranges found when the probe is satisfied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Satisfied {
    pub uid: Range,
    pub gid: Range,
}

fn find_in_path(path: &OsStr, name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path).any(|d| {
        d.join(name)
            .metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    })
}

/// First non-empty range for the user in a subuid/subgid file ("user:start:count" per line).
pub fn range_for(file: &Path, user: &str, uid: u32) -> Option<Range> {
    let text = std::fs::read_to_string(file).ok()?;
    let uid_s = uid.to_string();
    text.lines().find_map(|l| {
        let mut f = l.trim().split(':');
        let who = f.next()?;
        let start: u32 = f.next()?.parse().ok()?;
        let count: u32 = f.next()?.parse().ok()?;
        ((who == user && !user.is_empty()) || who == uid_s)
            .then_some(Range { start, count })
            .filter(|r| r.count > 0)
    })
}

/// Probe the environment. Every absent prerequisite is named, not only the first.
pub fn probe(env: &Env) -> Result<Satisfied, Vec<Missing>> {
    let mut missing = Vec::new();
    for h in ["newuidmap", "newgidmap"] {
        if !find_in_path(&env.path, h) {
            missing.push(Missing::Helper(h));
        }
    }
    let uid = range_for(&env.subuid, &env.user, env.uid);
    let gid = range_for(&env.subgid, &env.user, env.uid);
    if uid.is_none() {
        missing.push(Missing::Range("subuid"));
    }
    if gid.is_none() {
        missing.push(Missing::Range("subgid"));
    }
    match (uid, gid, missing.is_empty()) {
        (Some(uid), Some(gid), true) => Ok(Satisfied { uid, gid }),
        _ => Err(missing),
    }
}

/// The refusal text: names the mode, each absent prerequisite, and what the operator installs.
pub fn refusal_message(missing: &[Missing]) -> String {
    let names: Vec<String> = missing
        .iter()
        .map(|m| match m {
            Missing::Helper(h) => format!("{h} is not on PATH"),
            Missing::Range(f) => {
                format!("the invoking user has no range in the host {f} file")
            }
        })
        .collect();
    format!(
        "fastenv-ns: {FLAG} refused: {}. The operator installs the uidmap package (newuidmap and newgidmap) and adds a subordinate uid range to the host subuid file and a subordinate gid range to the host subgid file for the invoking user. The default one-to-one mode is unchanged and was not started.",
        names.join("; ")
    )
}

/// Message when the probe passes but the creation step is not part of this build.
pub fn not_wired_message(s: &Satisfied) -> String {
    format!(
        "fastenv-ns: {FLAG} refused: the probe passed (subuid {}+{}, subgid {}+{}) but creating the job namespace from a subordinate uid is not wired in this launcher build and is unproven on any host.",
        s.uid.start, s.uid.count, s.gid.start, s.gid.count
    )
}

/// argv for `newuidmap` or `newgidmap`: `<helper> <pid> (<inner> <outer> <count>)...`.
pub fn helper_argv(helper: &str, pid: i32, maps: &[(u32, u32, u32)]) -> Vec<String> {
    let mut a = vec![helper.to_owned(), pid.to_string()];
    for (inner, outer, count) in maps {
        a.push(inner.to_string());
        a.push(outer.to_string());
        a.push(count.to_string());
    }
    a
}

/// The map a job image identity gets: inner `id` is the first id of the subordinate range, so the
/// kuid that owns the namespace is one the invoking user does not match.
pub fn map_for(inner_id: u32, range: Range) -> (u32, u32, u32) {
    (inner_id, range.start, 1)
}

/// Remove the flag from the arguments before the first `--`. Returns whether it was present.
pub fn take_flag(args: &[std::ffi::OsString]) -> (bool, Vec<std::ffi::OsString>) {
    let mut found = false;
    let mut out = Vec::with_capacity(args.len());
    let mut past = false;
    for a in args {
        if !past && a == "--" {
            past = true;
        }
        if !past && a == FLAG {
            found = true;
        } else {
            out.push(a.clone());
        }
    }
    (found, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fake {
        dir: PathBuf,
    }
    impl Fake {
        fn new(tag: &str) -> Fake {
            let base = std::env::var_os("TMPDIR")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let dir = base.join(format!("fastenv-subid-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            Fake { dir }
        }
        fn helper(&self, name: &str, mode: u32) {
            let p = self.dir.join("bin").join(name);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        fn file(&self, name: &str, text: &str) {
            std::fs::write(self.dir.join(name), text).unwrap();
        }
        fn env(&self) -> Env {
            Env {
                path: self.dir.join("bin").into(),
                subuid: self.dir.join("subuid"),
                subgid: self.dir.join("subgid"),
                user: "alice".into(),
                uid: 1000,
            }
        }
    }
    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn complete(tag: &str) -> Fake {
        let f = Fake::new(tag);
        f.helper("newuidmap", 0o755);
        f.helper("newgidmap", 0o755);
        f.file("subuid", "bob:100000:65536\nalice:200000:65536\n");
        f.file("subgid", "1000:300000:1000\n");
        f
    }

    #[test]
    fn a_complete_environment_satisfies_the_probe() {
        let f = complete("ok");
        let s = probe(&f.env()).unwrap();
        assert_eq!(
            s.uid,
            Range {
                start: 200000,
                count: 65536
            }
        );
        assert_eq!(
            s.gid,
            Range {
                start: 300000,
                count: 1000
            }
        );
    }

    #[test]
    fn a_missing_newuidmap_is_refused_by_name_with_what_to_install() {
        let f = complete("nouid");
        std::fs::remove_file(f.dir.join("bin/newuidmap")).unwrap();
        let m = probe(&f.env()).unwrap_err();
        assert_eq!(m, vec![Missing::Helper("newuidmap")]);
        let msg = refusal_message(&m);
        assert!(msg.contains("--subordinate-uid refused"), "{msg}");
        assert!(msg.contains("newuidmap is not on PATH"), "{msg}");
        assert!(msg.contains("uidmap package"), "{msg}");
        assert!(msg.contains("subuid"), "{msg}");
        assert!(!msg.contains("newgidmap is not"), "{msg}");
    }

    #[test]
    fn a_missing_newgidmap_and_both_ranges_are_all_named() {
        let f = Fake::new("none");
        f.helper("newuidmap", 0o755);
        let m = probe(&f.env()).unwrap_err();
        assert_eq!(
            m,
            vec![
                Missing::Helper("newgidmap"),
                Missing::Range("subuid"),
                Missing::Range("subgid")
            ]
        );
    }

    #[test]
    fn a_helper_that_is_not_executable_counts_as_absent() {
        let f = complete("noexec");
        f.helper("newgidmap", 0o644);
        assert_eq!(
            probe(&f.env()).unwrap_err(),
            vec![Missing::Helper("newgidmap")]
        );
    }

    #[test]
    fn another_users_range_or_an_empty_range_does_not_satisfy() {
        let f = complete("other");
        f.file("subuid", "bob:100000:65536\nalice:200000:0\n");
        assert_eq!(probe(&f.env()).unwrap_err(), vec![Missing::Range("subuid")]);
        f.file("subuid", "bob:100000:65536\n");
        assert_eq!(probe(&f.env()).unwrap_err(), vec![Missing::Range("subuid")]);
    }

    #[test]
    fn a_missing_range_file_is_a_missing_range_not_a_panic() {
        let f = complete("nofile");
        std::fs::remove_file(f.dir.join("subgid")).unwrap();
        assert_eq!(probe(&f.env()).unwrap_err(), vec![Missing::Range("subgid")]);
    }

    #[test]
    fn the_flag_is_taken_only_before_the_command_separator() {
        let a: Vec<std::ffi::OsString> = ["--root", "/r", FLAG, "--", "x", FLAG]
            .iter()
            .map(Into::into)
            .collect();
        let (found, rest) = take_flag(&a);
        assert!(found);
        assert_eq!(rest.len(), 5);
        assert_eq!(rest.last().unwrap(), FLAG);
        let (found, rest) = take_flag(&a[..2]);
        assert!(!found);
        assert_eq!(rest.len(), 2);
    }

    #[test]
    fn helper_argv_and_map_are_built_without_running_anything() {
        let r = Range {
            start: 200000,
            count: 65536,
        };
        let argv = helper_argv("newuidmap", 42, &[map_for(1000, r)]);
        assert_eq!(argv, ["newuidmap", "42", "1000", "200000", "1"]);
        assert_ne!(
            map_for(1000, r).1,
            1000,
            "the outer id must not be the invoking uid"
        );
    }
}
