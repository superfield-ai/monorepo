// probe_refusal.rs — defeat runs 1 and 9 of redesign-architecture.md section 7,
// through the compiled `fastenv` binary.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md section 3 ("What fastenv
//     does on a host without the grant") and section 7
//
// These run on any host. Defeat run 1 proves the refusal path on a host
// without the fastenv host grant. Defeat run 9 makes a layer the job contract
// claims uninstallable with a seccomp filter on the test's own child, and
// proves `fastenv probe` and `fastenv exec` refuse by name and run no job.
// The runs that need the grant live in tests/grant_host.rs.

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::os::unix::process::CommandExt;
use std::process::{Command, Output};

use fastenv::grant::{self, Refusal};
use fastenv::ns::seccomp;

/// The exact text of section 3 for the errno this host's probe sees.
const SECTION_3: &str = "fastenv: refused: the fastenv host grant is missing on this host
(fastenv-ns lookup: ENOENT). fastenv needs a one-time operator step:
install fastenv-ns at /usr/local/libexec/fastenv/fastenv-ns and an
AppArmor profile that allows it userns (crates/fastenv/docs/redesign-architecture.md,
section 3). fastenv does not run jobs in a weaker mode.";

fn granted() -> bool {
    std::env::var("FASTENV_HOST_GRANT").as_deref() == Ok("1") || grant::probe().is_ok()
}

/// Run `fastenv <args>` under a seccomp filter that answers each call in
/// `denied` with `errno`, so the host looks like one without that layer.
fn fastenv_with_filter(args: &[&str], denied: &[libc::c_long], errno: i32) -> Output {
    let filter = seccomp::filter_denying(denied.iter().copied(), errno, false);
    let mut cmd = Command::new(fastenv_bin::path());
    cmd.args(args);
    // SAFETY: two syscalls on memory built before the fork.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            seccomp::install(&filter).map_err(std::io::Error::from_raw_os_error)
        });
    }
    cmd.output().expect("run fastenv")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim_end().to_owned()
}

/// Defeat run 1: without the grant, `fastenv probe` prints the section 3
/// text with the errno it saw and exits 3; `fastenv doctor` prints the same
/// lines.
#[test]
fn defeat_run_1_probe_refuses_without_the_grant() {
    let out = Command::new(fastenv_bin::path())
        .arg("probe")
        .output()
        .unwrap();
    if granted() {
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        return;
    }
    let expected = grant::probe().expect_err("this host has no grant");
    assert!(
        matches!(expected, Refusal::GrantMissing { .. }),
        "the layers install here, so the refusal names the grant: {expected}"
    );
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert_eq!(stderr(&out), expected.to_string());
    // On a host with no launcher at GRANT_PATH, the probe stops at the
    // lookup, and the text is section 3 word for word.
    if !std::path::Path::new(grant::GRANT_PATH).exists() {
        assert_eq!(stderr(&out), SECTION_3);
    }

    // `fastenv doctor` is a `redesign-pending` verb.
    #[cfg(feature = "redesign-pending")]
    {
        let doctor = Command::new(fastenv_bin::path())
            .arg("doctor")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&doctor.stdout);
        assert!(
            text.contains(&expected.to_string()),
            "doctor must print the probe's lines:\n{text}"
        );
        assert_ne!(doctor.status.code(), Some(0));
    }
}

/// Defeat run 9: a kernel with no Landlock (ENOSYS) or Landlock ABI 0 fails
/// the probe by name, exit 1, even where the grant would pass.
#[test]
fn defeat_run_9_no_landlock_fails_the_probe() {
    for (errno, name) in [(libc::ENOSYS, "ENOSYS"), (0, "EOPNOTSUPP")] {
        let out = fastenv_with_filter(&["probe"], &[libc::SYS_landlock_create_ruleset], errno);
        let text = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{text}");
        assert_eq!(
            text,
            Refusal::LayerUnavailable {
                step: "landlock abi",
                errno: name.into()
            }
            .to_string()
        );
        assert!(text.contains("fastenv does not run jobs in a weaker mode"));
    }
}

/// Defeat run 9: a host where the seccomp filter cannot be installed fails
/// the probe by name, exit 1.
#[test]
fn defeat_run_9_no_seccomp_fails_the_probe() {
    let out = fastenv_with_filter(&["probe"], &[libc::SYS_seccomp], libc::EINVAL);
    let text = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert_eq!(
        text,
        Refusal::LayerUnavailable {
            step: "seccomp filter",
            errno: "EINVAL".into()
        }
        .to_string()
    );
}

/// Defeat run 9: with a layer missing, `fastenv exec` refuses before it
/// reads the data root, so no job runs and nothing is created.
// `fastenv exec` is a `redesign-pending` verb.
#[cfg(feature = "redesign-pending")]
#[test]
fn defeat_run_9_exec_runs_no_job_without_a_layer() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("ran");
    let root_arg = root.path().to_str().unwrap();
    let cmd = format!("touch {}", marker.display());
    let out = fastenv_with_filter(
        &[
            "--root", root_arg, "exec", "any-fork", "--", "sh", "-c", &cmd,
        ],
        &[libc::SYS_landlock_create_ruleset],
        libc::ENOSYS,
    );
    let text = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("(landlock abi: ENOSYS)"), "{text}");
    assert!(!marker.exists());
    assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
}

/// Section 4 and defeat run 6, through the binary: a job request with
/// backend docker is refused before the probe, exit 1.
// `fastenv exec` is a `redesign-pending` verb.
#[cfg(feature = "redesign-pending")]
#[test]
fn a_docker_job_request_is_refused_by_the_binary() {
    let root = tempfile::tempdir().unwrap();
    let out = Command::new(fastenv_bin::path())
        .args(["--root", root.path().to_str().unwrap()])
        .args(["exec", "--backend", "docker", "any-fork", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        Refusal::WrongBackend {
            backend: "docker".into()
        }
        .to_string()
    );
}

/// There is one tier: no flag selects another, or lowers it.
// `fastenv exec` is a `redesign-pending` verb.
#[cfg(feature = "redesign-pending")]
#[test]
fn no_require_tier_flag_exists() {
    let out = Command::new(fastenv_bin::path())
        .args(["exec", "--require-tier", "grant", "f", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("unexpected argument '--require-tier'"));
}

/// `--network` parses exactly the five words. `--backend docker` is refused right after parsing,
/// so no case starts a job.
// `fastenv exec` is a `redesign-pending` verb.
#[cfg(feature = "redesign-pending")]
#[test]
fn exec_network_accepts_exactly_the_five_words() {
    let run = |word: &str| {
        Command::new(fastenv_bin::path())
            .args(["exec", "--backend", "docker", "--network", word])
            .args(["any-fork", "--", "true"])
            .output()
            .unwrap()
    };
    let words = [
        "host",
        "none",
        "package-mirror-only",
        "allowlist",
        "audited-egress",
    ];
    for word in words {
        let out = run(word);
        assert_eq!(out.status.code(), Some(1), "{word}: {}", stderr(&out));
    }
    for word in ["Host", "audited", "package_mirror_only", "bridge", ""] {
        let out = run(word);
        assert_eq!(out.status.code(), Some(2), "{word:?}: {}", stderr(&out));
    }
    let listed = format!("[possible values: {}]", words.join(", "));
    let out = run("bridge");
    assert!(stderr(&out).contains(&listed), "{}", stderr(&out));
}
