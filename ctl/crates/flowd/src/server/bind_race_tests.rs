//! Wider version of the bind race test (`flowd-test-flakes-and-idle-start`):
//! 32 binders instead of 8, so a stress loop widens the window the claim
//! lock closes. The deterministic proof of the fix (a binder between
//! `bind()` and `listen()` is never unlinked) is in
//! `forge_core::bound`'s `bound_claim_tests.rs`.

use super::{bind, BindError};

#[test]
fn bind_race_exactly_one_of_thirty_two_binders_wins() {
    let dir = std::env::temp_dir().join(format!(
        "flowd-bind-race-32-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket_path = std::sync::Arc::new(dir.join("flowd.sock"));
    let handles: Vec<_> = (0..32)
        .map(|_| {
            let socket_path = std::sync::Arc::clone(&socket_path);
            std::thread::spawn(move || bind(&socket_path))
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let winners = results.iter().filter(|r| r.is_ok()).count();
    let losers = results
        .iter()
        .filter(|r| matches!(r, Err(BindError::LostRace)))
        .count();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(winners, 1, "{results:?}");
    assert_eq!(losers, 31, "{results:?}");
}
