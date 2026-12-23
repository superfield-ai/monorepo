//! What `melt cred` puts before the user's arguments: the flags the settings file holds and the user left out, and
//! the command of each child role a `core` start configures.
//!
//! [`FLAGS`] is the whole list of settings flags, and [`CHILD_ROLES`] of child commands. An argument the user gave is
//! never changed, moved or removed. A flag counts as given when the word stands anywhere in the user's arguments, so
//! Melt needs no knowledge of which CCSD flags take a value. A word that is really another flag's value can then only
//! stop a fill, or fill a child command CCSD refuses by name.
//!
//! Canonical doc: "Project settings for `melt cred`" in `melt/docs/design/deploy.md`.

use std::ffi::OsString;
use std::path::PathBuf;

use super::settings::Settings;

/// One flag of one role and its values, one for each time the flag is given.
type Flag = (&'static str, &'static str, fn(&Settings) -> Vec<String>);

/// In the order they are filled.
const FLAGS: &[Flag] = &[
    ("core", "--socket", |s| one(&s.socket)),
    ("core", "--store", |s| one(&s.store)),
    ("core", "--store-id", |s| one(&s.store_id)),
    ("core", "--profile", |s| one(&s.profile)),
    ("core", "--service-uid", |s| one(&s.users_service)),
    ("core", "--allow-uid", |s| each(&s.users_allow)),
    ("core", "--admin", |s| each(&s.users_admin)),
    ("core", "--pg-broker", |s| {
        s.users_pg_brokers
            .iter()
            .map(|(uid, provider)| format!("{uid}={provider}"))
            .collect()
    }),
    ("core", "--seal-service", |s| one(&s.seal_socket)),
    ("core", "--seal-service-uid", |s| one(&s.seal_uid)),
    ("core", "--seal-service-key", |s| one(&s.seal_key)),
    ("ctl", "--socket", |s| one(&s.socket)),
    ("seal-service", "--dir", |s| one(&s.seal_dir)),
    ("seal-service", "--socket", |s| one(&s.seal_socket)),
    ("seal-service", "--allow-uid", |s| one(&s.users_core)),
    ("pg-broker", "--core-socket", |s| one(&s.socket)),
    ("provider-broker", "--core-socket", |s| one(&s.socket)),
    ("proxy", "--core-socket", |s| one(&s.socket)),
    ("monitor", "--core-socket", |s| one(&s.socket)),
    ("mcp", "--core-socket", |s| one(&s.socket)),
    ("audit-shipper", "--core-socket", |s| one(&s.socket)),
];

/// A flag of `core` that is not filled beside another, because `ccsd` refuses the two together.
const EXCLUDED_BY: &[(&str, &str)] = &[
    ("--store-id", "--create-store"),
    ("--seal-service", "--migrate-from-software-kek"),
];

/// Each child role of `core`: the flag that configures it, the flag of its program and the flag of one leading
/// argument. `ccsd` refuses a program flag for a role that is not configured.
const CHILD_ROLES: &[(&str, &str, &str, &str)] = &[
    (
        "pg-broker",
        "--pg-workload",
        "--pg-broker-bin",
        "--pg-broker-arg",
    ),
    ("proxy", "--proxy-workload", "--proxy-bin", "--proxy-arg"),
    ("monitor", "--monitor", "--monitor-bin", "--monitor-arg"),
    (
        "audit-shipper",
        "--audit-shipper",
        "--audit-shipper-bin",
        "--audit-shipper-arg",
    ),
];

fn one<T: ToString>(v: &Option<T>) -> Vec<String> {
    v.iter().map(T::to_string).collect()
}

fn each(v: &[u32]) -> Vec<String> {
    v.iter().map(u32::to_string).collect()
}

/// The arguments CCSD's entry point for `role` gets: the filled flags, then `user`. `melt` finds the running program.
pub fn fill(
    role: &str,
    settings: &Settings,
    user: Vec<OsString>,
    melt: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<Vec<OsString>, String> {
    // `ccsd-ctl` reads `--socket` as its first argument only. Later the word belongs to the command.
    let read = if role == "ctl" {
        &user[..user.len().min(1)]
    } else {
        &user[..]
    };
    let given = |flag: &str| read.iter().any(|a| a == flag);
    let mut out: Vec<OsString> = Vec::new();
    for (_, flag, values) in FLAGS.iter().filter(|f| f.0 == role) {
        let excluded = role == "core" && EXCLUDED_BY.iter().any(|(f, by)| f == flag && given(by));
        if given(flag) || excluded {
            continue;
        }
        for value in values(settings) {
            out.push(flag.into());
            out.push(value.into());
        }
    }
    if role == "core" {
        let mut children = CHILD_ROLES
            .iter()
            .filter(|(_, trigger, bin, arg)| given(trigger) && !given(bin) && !given(arg))
            .peekable();
        if children.peek().is_some() {
            let melt = melt().map_err(|e| format!("cannot find the running program: {e}"))?;
            for (child, _, bin, arg) in children {
                out.push(bin.into());
                out.push(melt.clone().into());
                for word in ["cred", "--no-settings", child] {
                    out.push(arg.into());
                    out.push(word.into());
                }
            }
        }
    }
    out.extend(user);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled(role: &str, settings: &Settings, user: &[&str]) -> Vec<String> {
        let user = user.iter().map(OsString::from).collect();
        fill(role, settings, user, || Ok("/bin/melt".into()))
            .unwrap()
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect()
    }

    #[test]
    fn every_filled_role_is_a_role() {
        let roles = FLAGS
            .iter()
            .map(|f| f.0)
            .chain(CHILD_ROLES.iter().map(|c| c.0));
        for role in roles {
            assert!(super::super::ROLES.iter().any(|r| r.name == role), "{role}");
        }
    }

    #[test]
    fn a_repeated_flag_is_filled_whole_or_not_at_all() {
        let s = Settings {
            users_allow: vec![1, 2],
            users_admin: vec![1, 2],
            ..Settings::default()
        };
        assert_eq!(
            filled("core", &s, &["--admin", "7"]),
            ["--allow-uid", "1", "--allow-uid", "2", "--admin", "7"]
        );
    }

    #[test]
    fn a_later_socket_word_of_ctl_is_the_commands() {
        let s = Settings {
            socket: Some("/c".into()),
            ..Settings::default()
        };
        let user = ["secret", "--socket", "/x"];
        assert_eq!(
            filled("ctl", &s, &user),
            ["--socket", "/c", "secret", "--socket", "/x"]
        );
        assert_eq!(filled("ctl", &s, &[]), ["--socket", "/c"]);
        assert_eq!(filled("ctl", &s, &["--socket"]), ["--socket"]);
    }

    #[test]
    fn a_child_command_is_for_core_with_its_trigger() {
        let s = Settings::default();
        let user = ["--monitor", "M"];
        assert_eq!(filled("pg-broker", &s, &user), user);
        assert_eq!(
            filled("core", &s, &user),
            [
                "--monitor-bin",
                "/bin/melt",
                "--monitor-arg",
                "cred",
                "--monitor-arg",
                "--no-settings",
                "--monitor-arg",
                "monitor",
                "--monitor",
                "M"
            ]
        );
        assert_eq!(filled("core", &s, &["--store", "D"]), ["--store", "D"]);
    }

    #[test]
    fn a_program_that_is_not_found_stops_only_a_start_that_needs_it() {
        let run = |user: &[&str]| {
            fill(
                "core",
                &Settings::default(),
                user.iter().map(OsString::from).collect(),
                || Err(std::io::ErrorKind::NotFound.into()),
            )
        };
        assert!(run(&["--store", "D"]).is_ok());
        assert!(run(&["--pg-workload", "W"]).is_err());
    }
}
