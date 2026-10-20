//! A shared cluster refuses a test that put cluster-wide state in it.
//!
//! Roles belong to the cluster. The platform seed and melt-data's InitPlan create them, so a test that runs either
//! one and shares a cluster would change what its neighbours see. This is its own test binary, and one test, because
//! it pollutes its cluster on purpose.

use melt_runtime::testpg::shared;

fn panic_text(f: impl FnOnce() + std::panic::UnwindSafe) -> Option<String> {
    let err = std::panic::catch_unwind(f).err()?;
    err.downcast_ref::<String>()
        .cloned()
        .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
}

#[test]
fn a_shared_cluster_that_holds_a_role_refuses_to_hand_out_databases_and_names_it() {
    // A clean cluster hands out databases.
    let db = shared().database();
    let mut admin = db.connect();

    // A test creates a role through a database it was given, as `platform seed` does.
    admin
        .batch_execute("create role leaked_by_a_test nologin")
        .unwrap();
    let text = panic_text(|| {
        let _ = shared().database();
    })
    .expect("the cluster handed out a database while it held a role");
    assert!(text.contains("leaked_by_a_test"), "names the role: {text}");
    assert!(text.contains("testpg::start()"), "names the fix: {text}");
    admin.batch_execute("drop role leaked_by_a_test").unwrap();

    // The same through a template: a build that creates a role, as a seed does, is refused on the first copy.
    let text = panic_text(|| {
        let _ = shared().database_from("seed-with-a-role", |c| {
            c.batch_execute("create role made_by_a_seed nologin")
                .unwrap();
        });
    })
    .expect("a template build that created a role was accepted");
    assert!(text.contains("made_by_a_seed"), "names the role: {text}");
    admin.batch_execute("drop role made_by_a_seed").unwrap();

    // With the role gone the cluster hands out databases again.
    drop(shared().database());
}
