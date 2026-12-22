//! The program table and the entry functions, called inside this process.

use super::*;
use std::collections::BTreeSet;

#[test]
fn the_table_lists_exactly_the_shipped_binaries() {
    let have: BTreeSet<&str> = PROGRAMS.iter().map(|(n, _)| *n).collect();
    let want: BTreeSet<&str> = crate::artifacts::BINARIES.iter().copied().collect();
    let missing: Vec<_> = want.difference(&have).collect();
    let extra: Vec<_> = have.difference(&want).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "programs::PROGRAMS is missing {missing:?} and has the extra {extra:?}"
    );
    assert_eq!(PROGRAMS.len(), want.len(), "a name is listed twice");
    assert!(!have.contains("ccsd-idgw-fixture"));
}

/// The status of an entry function called in this test process. That the
/// assertion runs at all shows the function returned and ended nothing.
fn status(entry: fn(Vec<OsString>) -> ExitCode, args: &[&str]) -> String {
    format!("{:?}", entry(args.iter().map(OsString::from).collect()))
}

#[test]
fn the_seal_service_refusal_returns_status_2() {
    assert_eq!(
        status(ccsd_seal_service, &[]),
        format!("{:?}", ExitCode::from(2))
    );
}

#[test]
fn every_other_program_returns_status_2_for_an_unknown_argument() {
    let mut called = 0;
    for (name, entry) in PROGRAMS {
        if *name == "ccsd-seal-service" {
            continue;
        }
        assert_eq!(
            status(*entry, &["--no-such-argument"]),
            format!("{:?}", ExitCode::from(2)),
            "{name}"
        );
        called += 1;
    }
    assert_eq!(called, 8);
}
