//! Loopback tests for the revocation transport: port 0 on 127.0.0.1, no
//! fixed ports, no secret material.

use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU32;

const KEY: &[u8] = b"0123456789abcdef-test-key";

fn order() -> Order {
    Order {
        id: "rev-1".into(),
        kind: "secret".into(),
        subject: "tok".into(),
        generation: 1,
        reason: String::new(),
    }
}

fn ack(g: u64, denied: bool) -> Ack {
    Ack {
        applied_generation: g,
        denied_new_use: denied,
        sessions_revoked: 0,
        runs_cancelled: 2,
    }
}

fn serve(key: &[u8], h: impl Fn(Request) -> Reply + Send + Sync + 'static) -> Listener {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    Listener::spawn(l, key.to_vec(), Arc::new(h)).unwrap()
}

fn transport(l: &Listener, key: &[u8]) -> NetTransport {
    let mut t = NetTransport::new(
        BTreeMap::from([("n1".to_string(), l.addr().to_string())]),
        key.to_vec(),
    );
    t.io_timeout = Duration::from_secs(3);
    t
}

#[test]
fn an_order_is_delivered_and_the_ack_comes_back() {
    let l = serve(KEY, |r| match r {
        Request::Revoke { order } => Reply::Ack {
            ack: ack(order.generation, true),
        },
        _ => Reply::Done,
    });
    let got = transport(&l, KEY).deliver("n1", &order()).unwrap();
    assert_eq!(got.runs_cancelled, 2);
    assert_eq!(got.applied_generation, 1);
}

#[test]
fn a_stopped_listener_and_an_unknown_node_are_unreachable() {
    let l = serve(KEY, |_| Reply::Done);
    let t = transport(&l, KEY);
    l.stop();
    assert!(matches!(
        t.deliver("n1", &order()),
        Err(DeliverError::Unreachable(_))
    ));
    assert!(matches!(
        t.deliver("nobody", &order()),
        Err(DeliverError::Unreachable(_))
    ));
}

#[test]
fn an_answered_refusal_and_a_short_ack_are_failed_never_acked() {
    let l = serve(KEY, |_| Reply::Refused {
        reason: "cancelling runs failed".into(),
    });
    match transport(&l, KEY).deliver("n1", &order()) {
        Err(DeliverError::Failed(w)) => assert!(w.contains("cancelling")),
        other => panic!("{other:?}"),
    }
    let l = serve(KEY, |_| Reply::Ack { ack: ack(0, true) });
    assert!(matches!(
        transport(&l, KEY).deliver("n1", &order()),
        Err(DeliverError::Failed(_))
    ));
    let l = serve(KEY, |_| Reply::Ack { ack: ack(1, false) });
    assert!(matches!(
        transport(&l, KEY).deliver("n1", &order()),
        Err(DeliverError::Failed(_))
    ));
}

#[test]
fn an_unauthenticated_peer_is_refused_and_nothing_is_applied() {
    let calls = Arc::new(AtomicU32::new(0));
    let c = calls.clone();
    let l = serve(KEY, move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        Reply::Done
    });
    let wrong = b"a-different-key-entirely";
    assert!(matches!(
        transport(&l, wrong).deliver("n1", &order()),
        Err(DeliverError::Failed(_))
    ));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "handler ran for a stranger"
    );
}

#[test]
fn an_impostor_listener_cannot_forge_an_ack() {
    // Answers every request with an ack, but cannot sign it with the key.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let t = std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let mut w = s.try_clone().unwrap();
        writeln!(w, "deadbeef").unwrap();
        let mut r = BufReader::new(s);
        let _ = read_line(&mut r);
        let reply = serde_json::to_string(&Reply::Ack { ack: ack(9, true) }).unwrap();
        let env = Envelope {
            req: String::new(),
            reply,
            mac: sign(b"not-the-real-key-at-all", &["reply", "deadbeef", "x"]),
            refused: String::new(),
        };
        writeln!(w, "{}", serde_json::to_string(&env).unwrap()).unwrap();
    });
    let n = NetTransport::new(
        BTreeMap::from([("n1".into(), addr.to_string())]),
        KEY.to_vec(),
    );
    assert!(matches!(
        n.deliver("n1", &order()),
        Err(DeliverError::Failed(_))
    ));
    t.join().unwrap();
}

#[test]
fn a_short_key_is_refused() {
    assert!(Listener::spawn(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        b"short".to_vec(),
        Arc::new(|_| Reply::Done)
    )
    .is_err());
}
