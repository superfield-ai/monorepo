//! Which systemd scope runs flowd on this node, for the "flowd is not
//! running" hints (`flowd-refusal-names-real-policy-path`).
//!
//! A node that installed flowd as a `--user` unit has
//! `$XDG_CONFIG_HOME/systemd/user/flowd.service` (default
//! `~/.config/systemd/user/flowd.service`). Telling that operator to run
//! `systemctl status flowd` asks about a system unit that does not exist.

use std::path::{Path, PathBuf};

/// The `systemctl` status command for the flowd unit this node has.
pub fn status_command() -> &'static str {
    status_command_in(user_config_home().as_deref())
}

/// [`status_command`], reading the user unit from `config_home` rather than
/// the environment, so the choice is testable.
pub fn status_command_in(config_home: Option<&Path>) -> &'static str {
    let user_unit = config_home.map(|home| home.join("systemd/user/flowd.service"));
    if user_unit.is_some_and(|unit| unit.is_file()) {
        "systemctl --user status flowd (user service)"
    } else {
        "systemctl status flowd (system service)"
    }
}

fn user_config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("flowd-unit-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_user_unit_names_systemctl_user() {
        let home = scratch("user");
        std::fs::create_dir_all(home.join("systemd/user")).unwrap();
        std::fs::write(home.join("systemd/user/flowd.service"), "[Unit]\n").unwrap();
        assert_eq!(
            status_command_in(Some(&home)),
            "systemctl --user status flowd (user service)"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn no_user_unit_names_the_system_service() {
        let home = scratch("system");
        assert_eq!(
            status_command_in(Some(&home)),
            "systemctl status flowd (system service)"
        );
        assert_eq!(
            status_command_in(None),
            "systemctl status flowd (system service)"
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
