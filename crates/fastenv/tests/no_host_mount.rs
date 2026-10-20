// no_host_mount.rs — the guardrail for prd.md N-3 on the fork path.
//
// Canonical docs:
//   - crates/fastenv/docs/prd.md section 0.1 (N-3)
//   - crates/fastenv/docs/redesign-architecture.md (G-3)
//
// fork, discard, mount-path and unmount run on the host as the invoking user.
// fastenv never mounts or unmounts in the host mount namespace, so their
// sources must hold no mount call. The only overlay mount is in ns/mod.rs,
// made by fastenv-ns inside its own mount namespace.
//
// Defeat run: restore `rustix::mount::mount(..)` in src/fork.rs and this test
// fails, naming the file and line.

/// The sources that run on the host and must make no mount call.
const HOST_SOURCES: &[(&str, &str)] = &[
    ("src/fork.rs", include_str!("../src/fork.rs")),
    ("src/mount_path.rs", include_str!("../src/mount_path.rs")),
    ("src/discard.rs", include_str!("../src/discard.rs")),
];

/// Syscall wrappers that mount or unmount, matched as a whole word before `(`.
const MOUNT_FNS: &[&str] = &[
    "mount",
    "umount",
    "umount2",
    "unmount",
    "fsmount",
    "move_mount",
    "open_tree",
    "fsconfig",
    "mount_setattr",
];

/// Paths and names that only a mount call needs.
const MOUNT_NAMES: &[&str] = &["rustix::mount", "libc::mount", "SYS_mount", "MountFlags"];

/// True when `code` calls one of `MOUNT_FNS`: the name, not inside a longer
/// identifier, then optional spaces and `(`.
fn calls_mount_fn(code: &str) -> bool {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    MOUNT_FNS.iter().any(|f| {
        code.match_indices(f).any(|(at, _)| {
            let before = code[..at].chars().next_back();
            let after = code[at + f.len()..].trim_start();
            !before.is_some_and(ident) && after.starts_with('(')
        })
    })
}

/// Each code line (comments stripped) that names a mount call.
fn mount_calls(src: &str) -> Vec<(usize, String)> {
    src.lines()
        .enumerate()
        .filter_map(|(n, line)| {
            let code = line.split("//").next().unwrap_or("");
            (calls_mount_fn(code) || MOUNT_NAMES.iter().any(|m| code.contains(m)))
                .then(|| (n + 1, line.trim().to_owned()))
        })
        .collect()
}

#[test]
fn fork_discard_and_mount_path_make_no_mount_call() {
    let mut found = Vec::new();
    for (file, src) in HOST_SOURCES {
        for (line, text) in mount_calls(src) {
            found.push(format!("{file}:{line}: {text}"));
        }
    }
    assert!(
        found.is_empty(),
        "fastenv never mounts in the host mount namespace (prd.md N-3), \
         yet these lines make a mount call:\n{}",
        found.join("\n")
    );
}

/// The scan itself catches the calls this file guards against, so an empty
/// result above means the calls are gone, not that the scan is blind.
#[test]
fn the_scan_finds_a_mount_call() {
    let defeat = "use rustix::mount::{mount, MountFlags};\n\
                  mount(\"overlay\", &merged, \"overlay\", MountFlags::empty(), None)?;\n\
                  unsafe { libc::umount2(p, 0) };\n\
                  unmount (&merged, UnmountFlags::DETACH)?;\n\
                  // mount( in a comment is not a call\n\
                  fn refuses_a_host_mount() {}\n\
                  bail!(\"an operator must unmount it at a host mount\");\n";
    let lines: Vec<usize> = mount_calls(defeat).into_iter().map(|(n, _)| n).collect();
    assert_eq!(lines, vec![1, 2, 3, 4]);
}
