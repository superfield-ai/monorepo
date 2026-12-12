//! The pinned checkpoint store of `ccsd-ctl restore` (review of 11 December
//! 2026, finding C3): under hardened the install config decides, and argv
//! that differs is refused.

use super::*;

fn pin() -> CheckpointPin {
    CheckpointPin {
        socket: PathBuf::from("/run/ccsd/checkpoint.sock"),
        service_uid: 991,
        verifier_key: [0x44; 32],
    }
}

fn s(v: &str) -> String {
    v.to_string()
}

#[test]
fn a_hardened_restore_takes_the_store_from_the_install_config() {
    let p = pin();
    let (sock, key, uid) = checkpoint_target(true, Some(&p), None, None).ok().unwrap();
    assert_eq!((sock, key, uid), (p.socket.clone(), [0x44; 32], Some(991)));
    // The same values on argv are accepted.
    let k = s(&"44".repeat(32));
    let sk = s("/run/ccsd/checkpoint.sock");
    assert!(checkpoint_target(true, Some(&p), Some(&sk), Some(&k)).is_ok());
}

#[test]
fn a_hardened_restore_with_an_argv_key_or_socket_that_differs_is_refused() {
    let p = pin();
    let k = s(&"55".repeat(32));
    let refused = matches!(
        checkpoint_target(true, Some(&p), None, Some(&k)),
        Err(Failure::Refused(m)) if m.contains("--checkpoint-key differs")
    );
    assert!(refused, "an operator's own verifier key must be refused");
    let sk = s("/home/op/own.sock");
    let refused = matches!(
        checkpoint_target(true, Some(&p), Some(&sk), None),
        Err(Failure::Refused(m)) if m.contains("--checkpoint-socket differs")
    );
    assert!(
        refused,
        "an operator's own checkpoint store must be refused"
    );
    // No pin at all: argv alone never counts under hardened.
    let k = s(&"44".repeat(32));
    let refused = matches!(
        checkpoint_target(true, None, Some(&sk), Some(&k)),
        Err(Failure::Refused(m)) if m.contains("install config")
    );
    assert!(refused, "argv alone must be refused under hardened");
}

#[test]
fn development_keeps_argv_and_pins_the_uid_only_for_the_configs_socket() {
    let p = pin();
    let k = s(&"55".repeat(32));
    let sk = s("/home/op/own.sock");
    let (_, key, uid) = checkpoint_target(false, Some(&p), Some(&sk), Some(&k))
        .ok()
        .unwrap();
    assert_eq!((key, uid), ([0x55; 32], None));
    let sk = s("/run/ccsd/checkpoint.sock");
    let (_, _, uid) = checkpoint_target(false, Some(&p), Some(&sk), Some(&k))
        .ok()
        .unwrap();
    assert_eq!(uid, Some(991));
    assert!(checkpoint_target(false, None, None, Some(&k)).is_err());
}
