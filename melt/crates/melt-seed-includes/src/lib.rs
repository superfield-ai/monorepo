//! The layer-two DDL a seed file may `include`, by name, in one library both an app and `melt migrate` link.
//!
//! A seed file names the Melt crates whose tables it needs:
//!
//! ```json
//! {"version": 3, "include": ["melt-auth/authenticator", "melt-auth/password"], "statements": [...]}
//! ```
//!
//! [`layer_two`] is the resolver `melt_data::seed::parse_seed_with` takes, and [`parse_seed`] calls it. `melt migrate`
//! resolves through this same table, so an app that compiles its seed in (a start-time version check, or applying the
//! seed in tests) parses the file exactly as `melt migrate` does. It never keeps a copy of the names.
//!
//! The table lives here, not in `melt-data`, because `melt-auth` and `melt-queue` depend on `melt-data`, and the
//! reverse link would be a cycle (`docs/decisions.md`, 2026-11-07, "seed includes in a library").

use melt_data::seed::{self, Seed, SeedError};

/// The layer-two DDL a seed file may `include`, by name. Each is the crate's own constant, so a pin bump brings its
/// tables with it. The app's seed `version` still moves with every schema change, an included one too.
pub const INCLUDES: &[(&str, &[&str])] = &[
    (
        "melt-auth/authenticator",
        melt_auth::authenticator::AUTH_DDL,
    ),
    ("melt-auth/password", melt_auth::password::PASSWORD_DDL),
    ("melt-auth/passkey", melt_auth::passkey::PASSKEY_DDL),
    ("melt-queue", melt_queue::QUEUE_DDL),
];

/// The statements `include` names `name`, or `None` for a name no Melt crate defines. Pass it to
/// `melt_data::seed::parse_seed_with`.
pub fn layer_two(name: &str) -> Option<&'static [&'static str]> {
    INCLUDES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, ddl)| *ddl)
}

/// Read a seed file and resolve its `include` through [`layer_two`]: `melt_data::seed::parse_seed_with(text,
/// &layer_two)`. An unknown or repeated name is refused, and nothing connects to a database.
pub fn parse_seed(text: &str) -> Result<Seed, SeedError> {
    seed::parse_seed_with(text, &layer_two)
}

#[cfg(test)]
mod tests {
    use super::*;
    use melt_data::seed::Stmt;

    fn sql(seed: &Seed) -> Vec<&'static str> {
        seed.statements
            .iter()
            .map(|s| match s {
                Stmt::Sql(q) => *q,
                other => panic!("an included statement is not SQL: {other:?}"),
            })
            .collect()
    }

    /// Every name resolves to its crate's own DDL, which passes the seed's rules. Unknown and repeated names are
    /// refused.
    #[test]
    fn every_name_resolves_and_unknown_or_repeated_names_are_refused() {
        let mut names = Vec::new();
        for (name, ddl) in INCLUDES {
            assert_eq!(layer_two(name), Some(*ddl), "{name}");
            assert!(!ddl.is_empty(), "{name} has no DDL");
            let text = format!(r#"{{"version": 1, "include": ["{name}"], "statements": []}}"#);
            let seed = parse_seed(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(sql(&seed), ddl.to_vec(), "{name}");
            names.push(*name);
        }
        // The four names the seed format documents, and no other.
        assert_eq!(
            names,
            [
                "melt-auth/authenticator",
                "melt-auth/password",
                "melt-auth/passkey",
                "melt-queue"
            ]
        );

        // Every name at once, in reverse: the included statements run in the order named, before the file's own.
        let reversed: Vec<&str> = names.iter().rev().copied().collect();
        let text = format!(
            r#"{{"version": 2, "include": {}, "statements": ["CREATE TABLE IF NOT EXISTS app_t (id BIGINT PRIMARY KEY)"]}}"#,
            serde_list(&reversed)
        );
        let seed = parse_seed(&text).unwrap();
        let mut want: Vec<&str> = reversed
            .iter()
            .flat_map(|n| layer_two(n).unwrap().iter().copied())
            .collect();
        want.push("CREATE TABLE IF NOT EXISTS app_t (id BIGINT PRIMARY KEY)");
        assert_eq!(sql(&seed), want);

        assert_eq!(layer_two("melt-auth/nothing"), None);
        assert_eq!(layer_two("melt-auth"), None);
        let unknown = parse_seed(r#"{"version":1,"include":["melt-nope"],"statements":[]}"#)
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("unknown include"), "{unknown}");
        let twice =
            parse_seed(r#"{"version":1,"include":["melt-queue","melt-queue"],"statements":[]}"#)
                .unwrap_err()
                .to_string();
        assert!(twice.contains("included twice"), "{twice}");
    }

    fn serde_list(names: &[&str]) -> String {
        let quoted: Vec<String> = names.iter().map(|n| format!("{n:?}")).collect();
        format!("[{}]", quoted.join(", "))
    }
}
