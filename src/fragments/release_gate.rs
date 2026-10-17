// `release-hygiene-gate`: the release cycle's three unenforced steps, made
// into refusals at the moment the next feature starts. Starting work while a
// group's tag is due, while a promoted binary differs from trunk, or while
// the running flowd predates the client is how ctl went a week without tags
// and ran a stale daemon for seven hours; AGENTS.md's "The release cycle"
// said so in prose, and prose here has never held. The claim commands
// (`claim`, `select-next --claim`, `select-batch --claim`) call
// [`release_gate_refusals`] and refuse by name unless `--allow-stale-release`
// is passed, which is then recorded on the claim.

/// What a release binary under `<root>/target/release` reports against trunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleBinary {
    pub name: String,
    pub stamp: String,
    pub trunk: String,
}

/// The release binaries that differ from `trunk_sha` (short), from the
/// `--version` banner each prints. A missing `target/release` directory means
/// a repository that does not dogfood: nothing to check, nothing refused. A
/// binary that is missing or prints no banner counts as stale.
pub fn stale_release_binaries(release_dir: &std::path::Path, trunk_sha: &str) -> Vec<StaleBinary> {
    if !release_dir.is_dir() {
        return Vec::new();
    }
    let mut stale = Vec::new();
    for name in ["forgectl", "workctl", "flowd"] {
        let path = release_dir.join(name);
        if !path.is_file() {
            continue; // not every dogfooding repo promotes all three
        }
        let out = std::process::Command::new(&path).arg("--version").output();
        let stamp = out
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .and_then(|banner| banner_stamp(&banner))
            .unwrap_or_else(|| "unreadable".to_string());
        if stamp != trunk_sha {
            stale.push(StaleBinary {
                name: name.to_string(),
                stamp,
                trunk: trunk_sha.to_string(),
            });
        }
    }
    stale
}

/// `<name> <ver> (<sha>[-dirty|-unknown]) · ...` → `<sha>[-dirty|-unknown]`.
pub fn banner_stamp(banner: &str) -> Option<String> {
    let open = banner.find('(')?;
    let close = banner[open..].find(')')? + open;
    Some(banner[open + 1..close].to_string())
}

/// The refusal lines, one group per entry: due release tags, stale release
/// binaries, a stale daemon. Empty means the claim may proceed.
pub fn release_gate_refusals(
    db: &mut Database,
    trunk: &str,
    project_root: Option<&std::path::Path>,
    flowd_socket: &std::path::Path,
    now: u64,
) -> Vec<String> {
    let mut refusals = Vec::new();
    let due = release_due_groups(db, trunk);
    if !due.is_empty() {
        let mut lines = vec![format!(
            "release due: {} complete group(s) without a tag on {trunk}",
            due.len()
        )];
        lines.extend(release_reminder_lines(db, trunk, &due, now).into_iter().map(|l| format!("  {l}")));
        refusals.push(lines.join("\n"));
    }
    if let Some(root) = project_root {
        let trunk_sha = forge_git::run_in("git", &["rev-parse", "--short", trunk], root.to_str())
            .stdout
            .trim()
            .to_string();
        if !trunk_sha.is_empty() {
            let stale = stale_release_binaries(&root.join("target").join("release"), &trunk_sha);
            if !stale.is_empty() {
                let mut lines = vec![format!(
                    "release binaries differ from {trunk} ({trunk_sha}); promote them with: cargo release-all"
                )];
                for b in stale {
                    lines.push(format!("  {}: built at {}", b.name, b.stamp));
                }
                refusals.push(lines.join("\n"));
            }
        }
        if std::os::unix::net::UnixStream::connect(flowd_socket).is_ok() {
            if let Err(why) =
                forge_ci::daemon_version::refuse_if_daemon_stale(flowd_socket, root, "forgectl claim")
            {
                refusals.push(why);
            }
        }
    }
    refusals
}

/// Print the refusals and the one override. `true` when the claim may go on
/// (nothing refused, or the override was passed — in which case the caller
/// records `override_note` on the claim).
pub fn release_gate_allows(refusals: &[String], allow: bool) -> (bool, Option<String>) {
    if refusals.is_empty() {
        return (true, None);
    }
    for r in refusals {
        println!("{r}");
    }
    if allow {
        let note = refusals
            .iter()
            .map(|r| r.lines().next().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join("; ");
        println!("Claiming anyway (--allow-stale-release); recorded on the claim: {note}");
        (true, Some(note))
    } else {
        println!(
            "Refusing to claim until the release is caught up. Pass --allow-stale-release to \
             claim anyway; the override is recorded on the claim."
        );
        (false, None)
    }
}

#[cfg(test)]
mod release_gate_tests {
    use super::*;

    fn fake_binary(dir: &std::path::Path, name: &str, banner: &str) {
        let path = dir.join(name);
        let temp = dir.join(format!(
            ".{name}.tmp-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .unwrap();
        use std::io::Write;
        file.write_all(format!("#!/bin/sh\necho '{banner}'\n").as_bytes())
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        file.sync_all().unwrap();
        drop(file);
        std::fs::rename(&temp, &path).unwrap();
        std::fs::File::open(dir).unwrap().sync_all().unwrap();
    }

    #[test]
    fn a_binary_built_at_another_sha_or_dirty_is_stale_and_a_matching_one_is_not() {
        let dir = std::env::temp_dir().join(format!(
            "forge-release-gate-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        fake_binary(&dir, "forgectl", "forgectl 0.2.1 (abc1234) · by superfield.co");
        fake_binary(&dir, "workctl", "workctl 0.2.1 (abc1234-dirty) · by superfield.co");
        fake_binary(&dir, "flowd", "flowd 0.2.1 (0ldsha0) · by superfield.co");
        let stale = stale_release_binaries(&dir, "abc1234");
        let names: Vec<&str> = stale.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, vec!["workctl", "flowd"], "{stale:?}");
        assert_eq!(stale[0].stamp, "abc1234-dirty");
        // No release directory: a repository that does not dogfood.
        assert!(stale_release_binaries(&dir.join("nope"), "abc1234").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_override_is_recorded_and_the_refusal_names_the_flag() {
        let refusals = vec![
            "release due: 1 complete group(s) without a tag on main\n  forgectl release-tag g 2026.10.10".to_string(),
            "release binaries differ from main (abc1234); promote them with: cargo release-all".to_string(),
        ];
        assert_eq!(release_gate_allows(&[], false), (true, None));
        assert_eq!(release_gate_allows(&refusals, false), (false, None));
        let (ok, note) = release_gate_allows(&refusals, true);
        assert!(ok);
        let note = note.unwrap();
        assert!(note.starts_with("release due: 1 complete group(s)"), "{note}");
        assert!(note.contains("; release binaries differ"), "{note}");
    }
}
