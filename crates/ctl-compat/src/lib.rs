//! Hidden recovery compatibility for callers trained on the GitHub CLI.
//!
//! This crate deliberately contains policy, not a CLI: a higher-level tool can
//! reuse the inventory and guidance without inheriting `forgectl`'s clap tree.

/// The one answer assigned to each pinned command path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Classification {
    Redirect,
    Native,
}

/// A command path in the pinned gh vocabulary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry {
    pub path: &'static [&'static str],
    pub classification: Classification,
}

// This is intentionally an explicit, reviewable pin rather than accepting any
// unknown word. New gh releases require an inventory update before we claim
// coverage for them.
const REDIRECT: Classification = Classification::Redirect;
pub const INVENTORY: &[Entry] = &[
    Entry {
        path: &["alias", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["alias", "import"],
        classification: REDIRECT,
    },
    Entry {
        path: &["alias", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["alias", "set"],
        classification: REDIRECT,
    },
    Entry {
        path: &["api"],
        classification: REDIRECT,
    },
    Entry {
        path: &["attestation", "download"],
        classification: REDIRECT,
    },
    Entry {
        path: &["attestation", "verify"],
        classification: REDIRECT,
    },
    Entry {
        path: &["auth", "login"],
        classification: REDIRECT,
    },
    Entry {
        path: &["auth", "logout"],
        classification: REDIRECT,
    },
    Entry {
        path: &["auth", "refresh"],
        classification: REDIRECT,
    },
    Entry {
        path: &["auth", "setup-git"],
        classification: REDIRECT,
    },
    Entry {
        path: &["auth", "status"],
        classification: REDIRECT,
    },
    Entry {
        path: &["auth", "switch"],
        classification: REDIRECT,
    },
    Entry {
        path: &["auth", "token"],
        classification: REDIRECT,
    },
    Entry {
        path: &["browse"],
        classification: REDIRECT,
    },
    Entry {
        path: &["cache", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["cache", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "code"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "cp"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "create"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "edit"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "jupyter"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "logs"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "ports"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "rebuild"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "ssh"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "stop"],
        classification: REDIRECT,
    },
    Entry {
        path: &["codespace", "view"],
        classification: REDIRECT,
    },
    Entry {
        path: &["completion"],
        classification: REDIRECT,
    },
    Entry {
        path: &["config", "clear"],
        classification: REDIRECT,
    },
    Entry {
        path: &["config", "get"],
        classification: REDIRECT,
    },
    Entry {
        path: &["config", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["config", "set"],
        classification: REDIRECT,
    },
    Entry {
        path: &["extension", "browse"],
        classification: REDIRECT,
    },
    Entry {
        path: &["extension", "create"],
        classification: REDIRECT,
    },
    Entry {
        path: &["extension", "exec"],
        classification: REDIRECT,
    },
    Entry {
        path: &["extension", "install"],
        classification: REDIRECT,
    },
    Entry {
        path: &["extension", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["extension", "remove"],
        classification: REDIRECT,
    },
    Entry {
        path: &["extension", "search"],
        classification: REDIRECT,
    },
    Entry {
        path: &["extension", "upgrade"],
        classification: REDIRECT,
    },
    Entry {
        path: &["gist", "clone"],
        classification: REDIRECT,
    },
    Entry {
        path: &["gist", "create"],
        classification: REDIRECT,
    },
    Entry {
        path: &["gist", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["gist", "edit"],
        classification: REDIRECT,
    },
    Entry {
        path: &["gist", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["gist", "rename"],
        classification: REDIRECT,
    },
    Entry {
        path: &["gist", "view"],
        classification: REDIRECT,
    },
    Entry {
        path: &["gpg-key", "add"],
        classification: REDIRECT,
    },
    Entry {
        path: &["gpg-key", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["gpg-key", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "close"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "comment"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "create"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "develop"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "edit"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "lock"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "pin"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "reopen"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "status"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "transfer"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "unlock"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "unpin"],
        classification: REDIRECT,
    },
    Entry {
        path: &["issue", "view"],
        classification: REDIRECT,
    },
    Entry {
        path: &["label", "clone"],
        classification: REDIRECT,
    },
    Entry {
        path: &["label", "create"],
        classification: REDIRECT,
    },
    Entry {
        path: &["label", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["label", "edit"],
        classification: REDIRECT,
    },
    Entry {
        path: &["label", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["org", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "checkout"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "checks"],
        classification: Classification::Native,
    },
    Entry {
        path: &["pr", "close"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "comment"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "create"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "diff"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "edit"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "list"],
        classification: Classification::Native,
    },
    Entry {
        path: &["pr", "lock"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "merge"],
        classification: Classification::Native,
    },
    Entry {
        path: &["pr", "ready"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "reopen"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "review"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "revert"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "status"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "unlock"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "update-branch"],
        classification: REDIRECT,
    },
    Entry {
        path: &["pr", "view"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "close"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "copy"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "create"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "edit"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "item-add"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "item-archive"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "item-create"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "item-delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "item-edit"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "item-link"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "item-list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "item-remove"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "mark-template"],
        classification: REDIRECT,
    },
    Entry {
        path: &["project", "unlink"],
        classification: REDIRECT,
    },
    Entry {
        path: &["release", "create"],
        classification: REDIRECT,
    },
    Entry {
        path: &["release", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["release", "delete-asset"],
        classification: REDIRECT,
    },
    Entry {
        path: &["release", "download"],
        classification: REDIRECT,
    },
    Entry {
        path: &["release", "edit"],
        classification: REDIRECT,
    },
    Entry {
        path: &["release", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["release", "upload"],
        classification: REDIRECT,
    },
    Entry {
        path: &["release", "verify"],
        classification: REDIRECT,
    },
    Entry {
        path: &["release", "verify-asset"],
        classification: REDIRECT,
    },
    Entry {
        path: &["release", "view"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "archive"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "autolink"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "clone"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "create"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "deploy-key"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "edit"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "fork"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "gitignore"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "license"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "rename"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "set-default"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "sync"],
        classification: REDIRECT,
    },
    Entry {
        path: &["repo", "view"],
        classification: REDIRECT,
    },
    Entry {
        path: &["ruleset", "check"],
        classification: REDIRECT,
    },
    Entry {
        path: &["ruleset", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["ruleset", "view"],
        classification: REDIRECT,
    },
    Entry {
        path: &["run", "cancel"],
        classification: REDIRECT,
    },
    Entry {
        path: &["run", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["run", "download"],
        classification: REDIRECT,
    },
    Entry {
        path: &["run", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["run", "rerun"],
        classification: REDIRECT,
    },
    Entry {
        path: &["run", "view"],
        classification: REDIRECT,
    },
    Entry {
        path: &["run", "watch"],
        classification: REDIRECT,
    },
    Entry {
        path: &["search", "code"],
        classification: REDIRECT,
    },
    Entry {
        path: &["search", "commits"],
        classification: REDIRECT,
    },
    Entry {
        path: &["search", "issues"],
        classification: REDIRECT,
    },
    Entry {
        path: &["search", "prs"],
        classification: REDIRECT,
    },
    Entry {
        path: &["search", "repos"],
        classification: REDIRECT,
    },
    Entry {
        path: &["secret", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["secret", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["secret", "set"],
        classification: REDIRECT,
    },
    Entry {
        path: &["ssh-key", "add"],
        classification: REDIRECT,
    },
    Entry {
        path: &["ssh-key", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["ssh-key", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["status"],
        classification: REDIRECT,
    },
    Entry {
        path: &["variable", "delete"],
        classification: REDIRECT,
    },
    Entry {
        path: &["variable", "get"],
        classification: REDIRECT,
    },
    Entry {
        path: &["variable", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["variable", "set"],
        classification: REDIRECT,
    },
    Entry {
        path: &["workflow", "disable"],
        classification: REDIRECT,
    },
    Entry {
        path: &["workflow", "enable"],
        classification: REDIRECT,
    },
    Entry {
        path: &["workflow", "list"],
        classification: REDIRECT,
    },
    Entry {
        path: &["workflow", "run"],
        classification: REDIRECT,
    },
    Entry {
        path: &["workflow", "view"],
        classification: REDIRECT,
    },
    // Top-level surfaces introduced by newer gh releases. They are pinned too;
    // their evolving child vocabulary remains harmless trailing input until a
    // later inventory update gives a child a distinct policy.
    Entry {
        path: &["agent-task"],
        classification: REDIRECT,
    },
    Entry {
        path: &["co"],
        classification: REDIRECT,
    },
    Entry {
        path: &["copilot"],
        classification: REDIRECT,
    },
    Entry {
        path: &["discussion"],
        classification: REDIRECT,
    },
    Entry {
        path: &["licenses"],
        classification: REDIRECT,
    },
    Entry {
        path: &["preview"],
        classification: REDIRECT,
    },
    Entry {
        path: &["skill"],
        classification: REDIRECT,
    },
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Invocation {
    pub entry: &'static Entry,
    pub globals: Vec<String>,
    pub trailing: Vec<String>,
}

/// Return a recovery invocation only when the first non-gh-global words are a
/// complete pinned path. Canonical `forgectl` parsing therefore keeps priority.
pub fn recognize(argv: &[String], canonical_roots: &[&str]) -> Option<Invocation> {
    let (start, globals) = skip_globals(argv);
    let rest = &argv[start..];
    if rest
        .first()
        .is_some_and(|word| canonical_roots.contains(&word.as_str()))
    {
        return None;
    }
    let entry = INVENTORY
        .iter()
        .filter(|entry| {
            rest.starts_with(&entry.path.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        })
        .max_by_key(|entry| entry.path.len())?;

    if entry.classification == Classification::Native {
        return None;
    }

    Some(Invocation {
        entry,
        globals,
        trailing: rest[entry.path.len()..].to_vec(),
    })
}

fn skip_globals(argv: &[String]) -> (usize, Vec<String>) {
    let mut index = 0;
    let mut globals = Vec::new();
    while index < argv.len() {
        let flag = argv[index].as_str();
        let takes_value = matches!(
            flag,
            "--repo" | "-R" | "--hostname" | "-H" | "--color" | "--config"
        );
        if takes_value {
            globals.push(argv[index].clone());
            index += 1;
            if let Some(value) = argv.get(index) {
                globals.push(value.clone());
                index += 1;
            }
            continue;
        }
        if matches!(flag, "--paginate" | "--verbose" | "--help" | "--version") {
            globals.push(argv[index].clone());
            index += 1;
            continue;
        }
        if [
            "--repo=",
            "--hostname=",
            "--color=",
            "--config=",
            "-R=",
            "-H=",
        ]
        .iter()
        .any(|prefix| flag.starts_with(prefix))
        {
            globals.push(argv[index].clone());
            index += 1;
            continue;
        }
        break;
    }
    (index, globals)
}

pub fn guidance(invocation: &Invocation) -> String {
    let path = invocation.entry.path.join(" ");
    let canonical = match invocation.entry.path {
        ["pr", "merge"] => {
            "forgectl merge-feature <feature-id> (after its recorded gates are green)"
        }
        ["pr", "checks"] | ["run", ..] => {
            "forgectl sync-all <feature-id> or the host-side gate commands"
        }
        ["pr", ..] | ["issue", ..] => {
            "forgectl show-plan, forgectl show-feature <id>, and forgectl claim <id>"
        }
        _ => "forgectl --help and the project documentation",
    };
    let args = if invocation.globals.is_empty() && invocation.trailing.is_empty() {
        String::new()
    } else {
        format!(
            "\nCaptured compatibility arguments: {}",
            invocation
                .globals
                .iter()
                .chain(&invocation.trailing)
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    format!(
        "`{}` is a hidden gh-compatible recovery alias, not the supported interface.\nUse {}.{}",
        path, canonical, args
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn a(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn nested_path_and_arguments_are_captured() {
        let got = recognize(&a(&["pr", "create", "--draft", "title"]), &["show-plan"]).unwrap();
        assert_eq!(got.entry.path, &["pr", "create"]);
        assert_eq!(got.trailing, a(&["--draft", "title"]));
    }
    #[test]
    fn globals_before_path_are_accepted() {
        let got = recognize(&a(&["--repo", "o/r", "issue", "list"]), &[]).unwrap();
        assert_eq!(got.globals, a(&["--repo", "o/r"]));
    }
    #[test]
    fn equals_form_of_repo_global_is_accepted() {
        let got = recognize(&a(&["--repo=o/r", "issue", "list"]), &[]).unwrap();
        assert_eq!(got.globals, a(&["--repo=o/r"]));
    }
    #[test]
    fn canonical_root_wins() {
        assert!(recognize(&a(&["status"]), &["status"]).is_none());
    }
    #[test]
    fn every_path_is_unique_and_classified() {
        for (i, entry) in INVENTORY.iter().enumerate() {
            assert!(!entry.path.is_empty());
            assert!(INVENTORY[..i].iter().all(|other| other.path != entry.path));
        }
    }
    #[test]
    fn native_can_be_selected_over_redirect() {
        let entries = [
            Entry {
                path: &["x"],
                classification: Classification::Redirect,
            },
            Entry {
                path: &["x", "y"],
                classification: Classification::Native,
            },
        ];
        let selected = entries
            .iter()
            .filter(|e| ["x", "y"].as_slice().starts_with(e.path))
            .max_by_key(|e| e.path.len())
            .unwrap();
        assert_eq!(selected.classification, Classification::Native);
    }
}
