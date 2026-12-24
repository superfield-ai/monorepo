//! Defeat hooks never ship (`platform/docs/architecture.md`, "Defeat hooks never ship"; `platform/src/defeat.rs`).
//!
//! The shipped build, the binary cargo builds with Platform's default features, holds no reader for any
//! `x-defeat-*` header and no reader for `PLATFORM_DEFEAT`, the setting that arms a hook in the test-only defeat
//! build. Each defeat run in `billable_service_admission.rs`, `projects_service_enablement.rs`,
//! `eula_training_provenance.rs`, `reviewed_audit_dataset.rs`, and `service_requests.rs` sends the old headers to
//! the shipped build and shows the gate holds, then arms the hook in the defeat build and shows the gate breaks.

mod common;

use std::process::{Command, Stdio};

use common::defeat::{build, shipped, ENV, OLD_HEADERS};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn holds(haystack: &[u8], needle: &str) -> bool {
    let needle = needle.as_bytes();
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The shipped binary has no name to read a defeat switch by: no `x-defeat-` header name, in either case, no hook
/// name, and no `PLATFORM_DEFEAT` or `PLATFORM_DISPATCH_DEFEAT` setting. The defeat build of the same source has the setting
/// name, so the scan finds a switch when one is compiled in.
#[test]
fn the_shipped_build_has_no_defeat_switch_and_the_defeat_build_has_one() {
    let shipped_bytes = std::fs::read(shipped()).unwrap();
    for needle in ["x-defeat-", "X-Defeat-", ENV, "PLATFORM_DISPATCH_DEFEAT"] {
        assert!(
            !holds(&shipped_bytes, needle),
            "the shipped build {} holds {needle:?}",
            shipped().display()
        );
    }
    let hook_names = OLD_HEADERS
        .iter()
        .map(|h| h.trim_start_matches("x-defeat-"))
        .chain([
            "skip-admission-reservation",
            "fresh-operation-id-on-retry",
            "mark-dispatched-before-identity",
            "dataset-any-tenant",
            "accept-cancel-with-survivors",
            "leak-family-across-splits",
            "trust-ci-success-claim",
            "weaken-task-profile",
            "trust-asserted-provenance",
            "skip-promotion-approval",
            "promote-before-readiness",
            "skip-volume-ownership",
            "allow-platform-self-image",
            "skip-post-promotion-rollback",
            "keep-domain-claim",
            "follow-output-symlinks",
            "skip-credential-receipt-check",
            "skip-reconnect",
            "keep-snapshot-on-cancel",
            "skip-conversation-retention",
        ]);
    for name in hook_names {
        assert!(
            !holds(&shipped_bytes, name),
            "the shipped build holds the hook name {name}"
        );
    }

    let defeat_bytes = std::fs::read(build()).unwrap();
    assert!(
        holds(&defeat_bytes, ENV),
        "the defeat build reads {ENV}, so the scan must find it there"
    );
    assert!(holds(&defeat_bytes, "skip-payment-gate"));
}

fn server(exe: &std::path::Path, dir: &std::path::Path, hooks: &str) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", dir)
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
        .env(ENV, hooks);
    cmd
}

/// The defeat build refuses a hook name it does not know, so a misspelt defeat run cannot pass by testing
/// nothing. The shipped build never reads the setting, so the same value changes nothing there: it starts.
#[test]
fn only_the_defeat_build_reads_the_setting_and_it_refuses_an_unknown_hook() {
    let dir = std::path::Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!(
        "defeat-hooks-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let (mut child, _port) =
        common::spawn_ready(server(shipped(), &dir, "no-such-hook").stderr(Stdio::null()));
    let _ = child.kill();
    let _ = child.wait();

    let out = server(build(), &dir, "skip-payment-gate, no-such-hook")
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!out.status.success(), "the defeat build started");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("PLATFORM_DEFEAT names no known defeat hook: no-such-hook"),
        "{err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
