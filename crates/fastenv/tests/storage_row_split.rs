//! The storage catalog rows after the split of 5 November 2026. Plan: fastenv-native-service-profile-proven.
//!
//! `native-service` requires persistent volume fencing and no hard storage quota. The hostile-writer
//! profiles (`native-agent-proxy`, `ci-isolated`) keep hard quota. See "Storage row split, reconciled
//! 5 November 2026" in crates/fastenv/docs/service-seam.md.
//!
//! The check runs on the real `CATALOG`. The defeat runs feed it catalogs with the split undone, and
//! each must be reported.

use fastenv::conformance::{CATALOG, PROFILES};
use fastenv::quota::is_hostile_writer_profile;

const FENCING: &str = "storage-volumes-and-writer-fencing";
const HARD_QUOTA: &str = "storage-hard-quota";

/// (case id, profiles that require it), the part of a catalog the split is about.
type Rows = Vec<(&'static str, Vec<&'static str>)>;

fn rows_of_catalog() -> Rows {
    CATALOG
        .iter()
        .map(|c| (c.id, c.profiles.to_vec()))
        .collect()
}

fn requires(rows: &Rows, case: &str, profile: &str) -> bool {
    rows.iter()
        .any(|(id, ps)| *id == case && ps.contains(&profile))
}

/// Every way `rows` breaks the split. Empty means the split holds.
fn split_defects(rows: &Rows) -> Vec<String> {
    let mut out = Vec::new();
    for case in [FENCING, HARD_QUOTA] {
        if rows.iter().filter(|(id, _)| *id == case).count() != 1 {
            out.push(format!("{case} is not exactly one row"));
        }
    }
    for p in ["native-service", "native-agent-proxy", "ci-isolated"] {
        if !requires(rows, FENCING, p) {
            out.push(format!("{p} does not require volume fencing"));
        }
    }
    if requires(rows, HARD_QUOTA, "native-service") {
        out.push("native-service requires hard quota".into());
    }
    // Every profile quota.rs refuses without hard bounds requires the hard quota case.
    for p in PROFILES.iter().filter(|p| is_hostile_writer_profile(p)) {
        if !requires(rows, HARD_QUOTA, p) {
            out.push(format!("hostile writer {p} does not require hard quota"));
        }
    }
    // No row may bundle quota into a case native-service requires.
    for (id, ps) in rows {
        if id.contains("quota") && ps.contains(&"native-service") {
            out.push(format!("{id} bundles quota into a native-service case"));
        }
    }
    out
}

#[test]
fn native_service_requires_fencing_and_the_hostile_writers_keep_hard_quota() {
    let rows = rows_of_catalog();
    assert_eq!(split_defects(&rows), Vec::<String>::new());
    assert!(requires(&rows, FENCING, "native-service"));
    assert!(requires(&rows, HARD_QUOTA, "native-agent-proxy"));
    assert!(requires(&rows, HARD_QUOTA, "ci-isolated"));
    assert!(!requires(&rows, HARD_QUOTA, "native-service"));
    // The hostile writers are the two profiles quota.rs names, and both are real profiles.
    let hostile: Vec<_> = PROFILES
        .iter()
        .filter(|p| is_hostile_writer_profile(p))
        .collect();
    assert_eq!(hostile, [&"native-agent-proxy", &"ci-isolated"]);
    // The split proves nothing by itself. Hard quota is still a gap owned by an open feature. Fencing
    // has a body (feature `fastenv-native-service-case-bodies-network-and-volumes`, cases_network.rs)
    // that needs the operator's volume control, so a harness without one, like the fixture, leaves it
    // not covered: never a pass.
    let quota = CATALOG.iter().find(|c| c.id == HARD_QUOTA).unwrap();
    assert!(quota.run.is_none(), "{HARD_QUOTA} has no body yet");
    assert!(quota.gap.is_some(), "{HARD_QUOTA} must stay not covered");
    let fencing = CATALOG.iter().find(|c| c.id == FENCING).unwrap();
    assert!(fencing.run.is_some(), "{FENCING} has a body");
    let fx = fastenv::conformance::fixture::JournalFixture::new().advertising("native-service");
    let r = fastenv::conformance::run_profile(&fx, "native-service");
    let got = &r
        .result(FENCING)
        .expect("required by native-service")
        .outcome;
    assert!(
        matches!(got, fastenv::conformance::Outcome::NotCovered { .. }),
        "a harness with no volume control cannot pass {FENCING}: {got:?}"
    );
}

#[test]
fn defeat_runs_each_undo_the_split_and_are_reported() {
    // The bundled row back in place of the two.
    let bundled: Rows = rows_of_catalog()
        .into_iter()
        .filter(|(id, _)| *id != FENCING && *id != HARD_QUOTA)
        .chain([(
            "storage-volumes-fencing-and-hard-quota",
            vec![
                "native-worker",
                "native-agent-proxy",
                "native-service",
                "native-nested",
                "ci-isolated",
            ],
        )])
        .collect();
    let d = split_defects(&bundled);
    assert!(d.iter().any(|m| m.contains("bundles quota")), "{d:?}");
    assert!(d.iter().any(|m| m.contains("not exactly one row")), "{d:?}");

    // native-service put back on the hard quota row.
    let mut quota_on_service = rows_of_catalog();
    for (id, ps) in quota_on_service.iter_mut() {
        if *id == HARD_QUOTA {
            ps.push("native-service");
        }
    }
    let d = split_defects(&quota_on_service);
    assert!(
        d.contains(&"native-service requires hard quota".to_string()),
        "{d:?}"
    );

    // A hostile writer dropped from the hard quota row.
    for dropped in ["native-agent-proxy", "ci-isolated"] {
        let mut rows = rows_of_catalog();
        for (id, ps) in rows.iter_mut() {
            if *id == HARD_QUOTA {
                ps.retain(|p| *p != dropped);
            }
        }
        let d = split_defects(&rows);
        assert!(
            d.contains(&format!(
                "hostile writer {dropped} does not require hard quota"
            )),
            "{d:?}"
        );
    }

    // native-service dropped from the fencing row.
    let mut no_fence = rows_of_catalog();
    for (id, ps) in no_fence.iter_mut() {
        if *id == FENCING {
            ps.retain(|p| *p != "native-service");
        }
    }
    let d = split_defects(&no_fence);
    assert!(
        d.contains(&"native-service does not require volume fencing".to_string()),
        "{d:?}"
    );
}
