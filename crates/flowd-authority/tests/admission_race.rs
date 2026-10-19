// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::{DurableConfig, DurableStore};
use forge_flowd_protocol::SessionConstraints;
use std::sync::{Arc, Barrier};

const THREADS: usize = 32;

fn store_with_operator() -> (DurableStore, String) {
    let store = DurableStore::new_in_memory("race-test", DurableConfig::default()).unwrap();
    let (_, _, token) = store.bootstrap_operator("op-race").unwrap();
    let raw = token.as_str().to_string();
    (store, raw)
}

fn run_concurrently<F>(f: F) -> Vec<Result<(String, bool), flowd_authority::Code>>
where
    F: Fn(usize) -> Result<(String, bool), flowd_authority::Code> + Send + Sync + 'static,
{
    let f = Arc::new(f);
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|i| {
            let f = f.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                f(i)
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).collect()
}

#[test]
fn same_idempotency_key_admits_exactly_one() {
    let (store, token) = store_with_operator();
    let results = run_concurrently(move |_| {
        store
            .admit_operation(
                &token,
                "operation.read",
                None,
                "same-key",
                "digest-a",
                "read",
                "{}",
                false,
            )
            .map(|(id, recovered, _)| (id.to_string(), recovered))
            .map_err(|s| s.code())
    });
    let oks: Vec<_> = results.iter().map(|r| r.clone().unwrap()).collect();
    let fresh = oks.iter().filter(|(_, recovered)| !recovered).count();
    assert_eq!(fresh, 1, "exactly one request must be newly admitted");
    assert!(oks.iter().all(|(id, _)| *id == oks[0].0));
}

#[test]
fn one_action_credential_admits_exactly_one() {
    let (store, op_token) = store_with_operator();
    let (_, _, child) = store
        .create_child_session(
            &op_token,
            vec!["operation.read".to_string()],
            None,
            SessionConstraints::default(),
            false,
            600,
            Some("digest-oa".to_string()),
        )
        .unwrap();
    let child_token = child.as_str().to_string();
    let results = run_concurrently(move |i| {
        store
            .admit_operation(
                &child_token,
                "operation.read",
                None,
                &format!("key-{i}"),
                "digest-oa",
                "read",
                "{}",
                false,
            )
            .map(|(id, recovered, _)| (id.to_string(), recovered))
            .map_err(|s| s.code())
    });
    let admitted = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(admitted, 1, "one-action credential must admit exactly one");
    assert!(results
        .iter()
        .filter_map(|r| r.as_ref().err())
        .all(|c| *c == flowd_authority::Code::PermissionDenied));
}
