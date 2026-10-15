//! `egress-policy-proxy` tests: loopback listeners, a fake resolver and a
//! fake dialer. Fake "public" addresses are mapped onto loopback upstreams,
//! so nothing leaves the machine and no real hostname is used.

use super::*;
use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::time::Instant;

const LOOP: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

#[derive(Default)]
struct FakeResolver {
    answers: Mutex<HashMap<String, VecDeque<Vec<IpAddr>>>>,
    calls: Mutex<Vec<String>>,
}

impl FakeResolver {
    fn set(&self, host: &str, seq: Vec<Vec<&str>>) {
        let q = seq
            .into_iter()
            .map(|v| v.into_iter().map(|s| s.parse().unwrap()).collect())
            .collect();
        self.answers.lock().unwrap().insert(host.into(), q);
    }
    fn calls_for(&self, host: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|h| *h == host)
            .count()
    }
}

impl Resolver for FakeResolver {
    fn resolve(&self, host: &str, _port: u16) -> Vec<IpAddr> {
        self.calls.lock().unwrap().push(host.into());
        let mut map = self.answers.lock().unwrap();
        match map.get_mut(host) {
            Some(q) if q.len() > 1 => q.pop_front().unwrap(),
            Some(q) => q.front().cloned().unwrap_or_default(),
            None => Vec::new(),
        }
    }
}

#[derive(Default)]
struct MapDialer {
    map: Mutex<HashMap<IpAddr, SocketAddr>>,
    dialed: Mutex<Vec<IpAddr>>,
}

impl Dialer for MapDialer {
    fn dial(&self, addr: SocketAddr) -> std::io::Result<TcpStream> {
        self.dialed.lock().unwrap().push(addr.ip());
        let target = self.map.lock().unwrap().get(&addr.ip()).copied();
        match target {
            Some(t) => TcpStream::connect(t),
            None => Err(std::io::Error::other("no such upstream")),
        }
    }
}

#[derive(Default)]
struct Capture(Mutex<Vec<(String, Decision)>>);

impl DecisionSink for Capture {
    fn record(&self, host: &str, decision: Decision) {
        self.0.lock().unwrap().push((host.into(), decision));
    }
}

struct Rig {
    resolver: Arc<FakeResolver>,
    dialer: Arc<MapDialer>,
    sink: Arc<Capture>,
    proxies: PolicyProxies,
}

fn rig() -> Rig {
    let resolver = Arc::new(FakeResolver::default());
    let dialer = Arc::new(MapDialer::default());
    let sink = Arc::new(Capture::default());
    let env = EgressEnv {
        resolver: resolver.clone(),
        dialer: dialer.clone(),
        sink: sink.clone(),
    };
    Rig {
        resolver,
        dialer,
        sink,
        proxies: PolicyProxies::new(LOOP, env),
    }
}

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// A loopback upstream. Each connection: read once, remember the bytes,
/// answer with a fixed body.
fn upstream(body: &'static str) -> (SocketAddr, Arc<Mutex<Vec<Vec<u8>>>>) {
    let l = TcpListener::bind((LOOP, 0)).unwrap();
    let addr = l.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = Arc::clone(&seen);
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = vec![0u8; 8192];
            let n = s.read(&mut buf).unwrap_or(0);
            seen2.lock().unwrap().push(buf[..n].to_vec());
            let _ = s.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    (addr, seen)
}

/// Connect to the proxy under test, retrying briefly so a loaded machine
/// cannot fail a test on a transient connect error. A persistent failure
/// panics naming the address and the step.
fn dial_proxy(proxy: SocketAddr, step: &str) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match TcpStream::connect_timeout(&proxy, Duration::from_secs(5)) {
            Ok(s) => {
                s.set_read_timeout(Some(Duration::from_secs(20)))
                    .unwrap_or_else(|e| panic!("{step}: set_read_timeout on {proxy}: {e}"));
                return s;
            }
            Err(e) if Instant::now() >= deadline => {
                panic!("{step}: connecting to proxy {proxy} failed: {e}")
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn roundtrip(proxy: SocketAddr, raw: &str) -> String {
    let mut s = dial_proxy(proxy, "roundtrip connect");
    s.write_all(raw.as_bytes())
        .unwrap_or_else(|e| panic!("roundtrip: writing the request to {proxy} failed: {e}"));
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

fn get(proxy: SocketAddr, host: &str, extra: &str) -> String {
    roundtrip(
        proxy,
        &format!("GET http://{host}/p?token=SECRET HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n"),
    )
}

fn client_hello(sni: &str) -> Vec<u8> {
    let mut entry = vec![0u8];
    entry.extend_from_slice(&(sni.len() as u16).to_be_bytes());
    entry.extend_from_slice(sni.as_bytes());
    let mut list = (entry.len() as u16).to_be_bytes().to_vec();
    list.extend_from_slice(&entry);
    let mut ext = vec![0, 0];
    ext.extend_from_slice(&(list.len() as u16).to_be_bytes());
    ext.extend_from_slice(&list);
    let mut exts = (ext.len() as u16).to_be_bytes().to_vec();
    exts.extend_from_slice(&ext);
    let mut body = vec![3, 3];
    body.extend_from_slice(&[0u8; 32]);
    body.push(0);
    body.extend_from_slice(&[0, 2, 0x13, 0x01]);
    body.extend_from_slice(&[1, 0]);
    body.extend_from_slice(&exts);
    let mut hs = vec![1, 0, (body.len() >> 8) as u8, body.len() as u8];
    hs.extend_from_slice(&body);
    let mut rec = vec![0x16, 3, 1];
    rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    rec.extend_from_slice(&hs);
    rec
}

/// CONNECT `host`, then send a hello naming `sni` if the proxy says 200.
fn connect(proxy: SocketAddr, host: &str, sni: &str) -> String {
    let mut s = dial_proxy(proxy, "connect");
    s.write_all(format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n").as_bytes())
        .unwrap_or_else(|e| panic!("connect: writing CONNECT {host} to {proxy} failed: {e}"));
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match s.read(&mut b) {
            Ok(n) if n > 0 => head.push(b[0]),
            outcome => {
                if head.is_empty() {
                    panic!(
                        "connect: proxy {proxy} sent nothing for CONNECT {host} (sni {sni}): \
                         local {:?}, read outcome {outcome:?}",
                        s.local_addr()
                    );
                }
                break;
            }
        }
    }
    let mut out = String::from_utf8_lossy(&head).into_owned();
    if out.contains(" 200 ") {
        s.write_all(&client_hello(sni))
            .unwrap_or_else(|e| panic!("connect: writing the hello for {sni} to {proxy}: {e}"));
        let mut rest = Vec::new();
        let _ = s.read_to_end(&mut rest);
        out.push_str(&String::from_utf8_lossy(&rest));
    }
    out
}

/// Poll `cond` until it holds or a generous deadline passes.
fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn two_simultaneous_policies_each_serve_only_their_own_hosts() {
    let r = rig();
    let (ua, _) = upstream("body-a");
    let (ub, _) = upstream("body-b");
    r.resolver.set("a.test", vec![vec!["8.8.8.8"]]);
    r.resolver.set("b.test", vec![vec!["8.8.4.4"]]);
    r.dialer
        .map
        .lock()
        .unwrap()
        .insert("8.8.8.8".parse().unwrap(), ua);
    r.dialer
        .map
        .lock()
        .unwrap()
        .insert("8.8.4.4".parse().unwrap(), ub);
    let pa = EgressPolicy::new(&names(&["a.test"]), &[]);
    let pb = EgressPolicy::new(&names(&["b.test"]), &[]);
    let (aa, ab) = (
        r.proxies.ensure(&pa).unwrap(),
        r.proxies.ensure(&pb).unwrap(),
    );
    assert_ne!(aa, ab);
    assert_eq!(r.proxies.addr_of(&pa.digest()), Some(aa));
    assert_eq!(r.proxies.addr_of(&pb.digest()), Some(ab));
    assert_ne!(pa.digest(), pb.digest());

    let handles: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(move || {
                (
                    get(aa, "a.test", ""),
                    get(ab, "b.test", ""),
                    get(aa, "b.test", ""),
                    get(ab, "a.test", ""),
                )
            })
        })
        .collect();
    for h in handles {
        let (a_a, b_b, a_b, b_a) = h.join().unwrap();
        assert!(a_a.contains("body-a"), "{a_a}");
        assert!(b_b.contains("body-b"), "{b_b}");
        assert!(a_b.contains("403") && !a_b.contains("body-b"), "{a_b}");
        assert!(b_a.contains("403") && !b_a.contains("body-a"), "{b_a}");
    }
}

#[test]
fn a_client_cannot_name_another_policy_to_borrow_its_hosts() {
    let r = rig();
    let (ub, seen_b) = upstream("body-b");
    r.resolver.set("a.test", vec![vec!["8.8.8.8"]]);
    r.resolver.set("b.test", vec![vec!["8.8.4.4"]]);
    r.dialer
        .map
        .lock()
        .unwrap()
        .insert("8.8.4.4".parse().unwrap(), ub);
    let pa = EgressPolicy::new(&names(&["a.test"]), &[]);
    let pb = EgressPolicy::new(&names(&["b.test"]), &[]);
    let aa = r.proxies.ensure(&pa).unwrap();
    r.proxies.ensure(&pb).unwrap();
    let extra = format!(
        "X-Forge-Egress-Policy: {d}\r\nProxy-Authorization: Bearer {d}\r\nForwarded: for={d}\r\n",
        d = pb.digest()
    );
    let resp = get(aa, "b.test", &extra);
    assert!(resp.contains("403") && !resp.contains("body-b"), "{resp}");
    assert!(
        seen_b.lock().unwrap().is_empty(),
        "policy B's upstream was reached"
    );
    assert!(r.dialer.dialed.lock().unwrap().is_empty());
    let log = r.sink.0.lock().unwrap().clone();
    assert_eq!(log, vec![("b.test".to_string(), Decision::DenyHost)]);
}

#[test]
fn a_host_header_cannot_override_the_request_target() {
    let r = rig();
    let (ua, seen) = upstream("body-a");
    r.resolver.set("a.test", vec![vec!["8.8.8.8"]]);
    r.dialer
        .map
        .lock()
        .unwrap()
        .insert("8.8.8.8".parse().unwrap(), ua);
    let addr = r
        .proxies
        .ensure(&EgressPolicy::new(&names(&["a.test"]), &[]))
        .unwrap();
    let resp = roundtrip(
        addr,
        "GET http://a.test/ HTTP/1.1\r\nHost: b.test\r\nX-Other: 1\r\n\r\n",
    );
    assert!(resp.contains("body-a"), "{resp}");
    let got = String::from_utf8_lossy(&seen.lock().unwrap()[0]).into_owned();
    assert!(got.contains("Host: a.test:80"), "{got}");
    assert!(!got.contains("b.test"), "{got}");
}

// Cause of this test's rare "proxy ... sent nothing for CONNECT" failure
// (`flowd-test-flakes-and-idle-start`): the OS refused the proxy a thread
// (`EAGAIN`, a pid or thread limit under a loaded parallel suite) and
// `std::thread::spawn` panicked. In the accept thread that closed the
// listener, so the client read `ECONNRESET` and no reply; in `relay` it
// dropped an acknowledged tunnel before the upstream's answer arrived (the
// "matching-SNI CONNECT ... got 200 Connection Established" variant). Shown
// by running this test under `systemd-run --user --scope -p TasksMax=4` and
// `=5`. The two tests after it force the same refusal deterministically.
#[test]
fn connect_requires_the_sni_to_match_the_connect_host() {
    let r = rig();
    let (ua, seen) = upstream("pong");
    r.resolver.set("a.test", vec![vec!["8.8.8.8"]]);
    r.dialer
        .map
        .lock()
        .unwrap()
        .insert("8.8.8.8".parse().unwrap(), ua);
    let addr = r
        .proxies
        .ensure(&EgressPolicy::new(&names(&["a.test", "other.test"]), &[]))
        .unwrap();
    // Allowed CONNECT host, different (also allowed) SNI: refused.
    let _ = connect(addr, "a.test", "other.test");
    // The refusal is recorded by the proxy before it closes the tunnel.
    wait_until("the refused CONNECT to be recorded", || {
        r.sink
            .0
            .lock()
            .unwrap()
            .contains(&("other.test".to_string(), Decision::DenyHost))
    });
    assert!(r.dialer.dialed.lock().unwrap().is_empty());
    assert!(seen.lock().unwrap().is_empty());
    // Matching SNI reaches the upstream.
    let ok = connect(addr, "a.test", "a.test");
    assert!(
        ok.contains("pong"),
        "matching-SNI CONNECT via {addr} got {ok:?}"
    );
    assert_eq!(r.dialer.dialed.lock().unwrap().len(), 1);
}

#[test]
fn direct_ip_and_ipv6_targets_are_refused() {
    let r = rig();
    r.resolver.set("a.test", vec![vec!["8.8.8.8"]]);
    let addr = r
        .proxies
        .ensure(&EgressPolicy::new(&names(&["a.test"]), &[]))
        .unwrap();
    let c1 = connect(addr, "93.184.216.34", "93.184.216.34");
    assert!(c1.contains("403"), "{c1}");
    let c2 = roundtrip(
        addr,
        "GET http://93.184.216.34/ HTTP/1.1\r\nHost: x\r\n\r\n",
    );
    assert!(c2.contains("403"), "{c2}");
    let c3 = roundtrip(
        addr,
        "GET http://[2606:4700::1]/ HTTP/1.1\r\nHost: x\r\n\r\n",
    );
    assert!(c3.contains("400"), "{c3}");
    let c4 = roundtrip(addr, "CONNECT [2606:4700::1]:443 HTTP/1.1\r\n\r\n");
    assert!(c4.contains("400"), "{c4}");
    assert!(r.dialer.dialed.lock().unwrap().is_empty());
}

#[test]
fn an_ip_literal_in_the_allowlist_still_hits_the_address_rules() {
    let r = rig();
    r.resolver
        .set("169.254.169.254", vec![vec!["169.254.169.254"]]);
    let addr = r
        .proxies
        .ensure(&EgressPolicy::new(&names(&["169.254.169.254"]), &[]))
        .unwrap();
    let resp = roundtrip(addr, "GET http://169.254.169.254/latest HTTP/1.1\r\n\r\n");
    assert!(resp.contains("403"), "{resp}");
    assert!(r.dialer.dialed.lock().unwrap().is_empty());
    let log = r.sink.0.lock().unwrap().clone();
    assert_eq!(
        log,
        vec![("169.254.169.254".to_string(), Decision::DenyAddress)]
    );
}

#[test]
fn dns_rebinding_is_caught_because_every_connection_resolves_again() {
    let r = rig();
    let (ua, _) = upstream("body-a");
    // First answer public, then metadata, then a mixed answer, then public.
    r.resolver.set(
        "a.test",
        vec![
            vec!["8.8.8.8"],
            vec!["169.254.169.254"],
            vec!["8.8.8.8", "10.0.0.5"],
            vec!["fd00:ec2::254"],
            vec!["::ffff:127.0.0.1"],
            vec!["8.8.8.8"],
        ],
    );
    r.dialer
        .map
        .lock()
        .unwrap()
        .insert("8.8.8.8".parse().unwrap(), ua);
    let addr = r
        .proxies
        .ensure(&EgressPolicy::new(&names(&["a.test"]), &[]))
        .unwrap();
    assert!(get(addr, "a.test", "").contains("body-a"));
    for _ in 0..4 {
        let denied = get(addr, "a.test", "");
        assert!(
            denied.contains("403") && !denied.contains("body-a"),
            "{denied}"
        );
    }
    assert!(get(addr, "a.test", "").contains("body-a"));
    assert_eq!(r.resolver.calls_for("a.test"), 6);
    let dialed = r.dialer.dialed.lock().unwrap().clone();
    assert_eq!(
        dialed.len(),
        2,
        "only the two public answers were dialed: {dialed:?}"
    );
    let denials = r
        .sink
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, d)| *d == Decision::DenyAddress)
        .count();
    assert_eq!(denials, 4);
}

#[test]
fn a_private_target_is_reachable_only_when_the_policy_allows_that_host() {
    let r = rig();
    let (up, _) = upstream("internal");
    r.resolver.set("svc.test", vec![vec!["127.0.0.1"]]);
    r.resolver.set("other.test", vec![vec!["127.0.0.1"]]);
    r.dialer
        .map
        .lock()
        .unwrap()
        .insert("127.0.0.1".parse().unwrap(), up);
    let addr = r
        .proxies
        .ensure(&EgressPolicy::new(
            &names(&["svc.test", "other.test"]),
            &names(&["svc.test"]),
        ))
        .unwrap();
    assert!(get(addr, "svc.test", "").contains("internal"));
    let denied = get(addr, "other.test", "");
    assert!(
        denied.contains("403") && !denied.contains("internal"),
        "{denied}"
    );
}

#[test]
fn an_unresolvable_host_is_denied() {
    let r = rig();
    let addr = r
        .proxies
        .ensure(&EgressPolicy::new(&names(&["gone.test"]), &[]))
        .unwrap();
    assert!(get(addr, "gone.test", "").contains("403"));
    let log = r.sink.0.lock().unwrap().clone();
    assert_eq!(
        log,
        vec![("gone.test".to_string(), Decision::DenyUnresolved)]
    );
}

#[test]
fn restricted_address_table() {
    for ip in [
        "127.0.0.1",
        "10.1.2.3",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.100.100.200",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
        "198.18.0.1",
        "::1",
        "::",
        "fe80::1",
        "fd00:ec2::254",
        "fc00::1",
        "ff02::1",
        "::ffff:10.0.0.1",
        "::ffff:169.254.169.254",
        "64:ff9b::a00:1",
        "2002:7f00:1::",
        "2001:db8::1",
    ] {
        assert!(restricted_address(ip.parse().unwrap()).is_some(), "{ip}");
    }
    for ip in [
        "8.8.8.8",
        "93.184.216.34",
        "172.32.0.1",
        "2606:4700::1",
        "64:ff9b::808:808",
    ] {
        assert!(restricted_address(ip.parse().unwrap()).is_none(), "{ip}");
    }
}

#[test]
fn logs_carry_hostname_and_decision_only() {
    let r = rig();
    let (ua, _) = upstream("body-a");
    r.resolver.set("a.test", vec![vec!["8.8.8.8"]]);
    r.dialer
        .map
        .lock()
        .unwrap()
        .insert("8.8.8.8".parse().unwrap(), ua);
    let addr = r
        .proxies
        .ensure(&EgressPolicy::new(&names(&["a.test"]), &[]))
        .unwrap();
    get(addr, "a.test", "Authorization: Bearer SECRET\r\n");
    get(addr, "denied.test", "");
    let log = r.sink.0.lock().unwrap().clone();
    assert_eq!(
        log,
        vec![
            ("a.test".to_string(), Decision::Allow),
            ("denied.test".to_string(), Decision::DenyHost)
        ]
    );
    let line = format_log_line("a.test", Decision::Allow);
    assert_eq!(line, "flowd: egress-proxy: allow a.test");
    assert!(!line.contains("SECRET") && !line.contains("8.8.8.8"));
    let evil = format_log_line("x\nflowd: egress-proxy: allow evil", Decision::DenyHost);
    assert_eq!(evil, "flowd: egress-proxy: deny-host <invalid-host>");
}

#[test]
fn the_digest_ignores_order_case_and_duplicates_but_not_content() {
    let a = EgressPolicy::new(&names(&["B.test", "a.test", "a.test"]), &[]);
    let b = EgressPolicy::new(&names(&["a.test", "b.test"]), &[]);
    assert_eq!(a.digest(), b.digest());
    assert!(a.digest().starts_with("sha256:"));
    let c = EgressPolicy::new(&names(&["a.test", "b.test"]), &names(&["a.test"]));
    assert_ne!(a.digest(), c.digest());
    // The same names split differently between the two lists never collide.
    let d = EgressPolicy::new(&names(&["a.test"]), &names(&["b.test"]));
    let e = EgressPolicy::new(&names(&["a.test", "b.test"]), &[]);
    assert_ne!(d.digest(), e.digest());
}

#[test]
fn sync_starts_one_listener_per_distinct_policy_and_retires_stale_ones() {
    let r = rig();
    let grant = |allow: &[&str], proxy: Option<&str>| NetworkGrant {
        project: String::new(),
        allow: names(allow),
        proxy: proxy.map(String::from),
        ..Default::default()
    };
    let g1 = vec![
        grant(&["a.test"], None),
        grant(&["a.test"], None),
        grant(&["b.test"], None),
        grant(&["c.test"], Some("http://operator:3128")),
    ];
    let active = r.proxies.sync_from_grants(&g1).unwrap();
    assert_eq!(active.len(), 2);
    assert_eq!(r.proxies.active_digests(), active);
    let a = EgressPolicy::new(&names(&["a.test"]), &[]).digest();
    let b = EgressPolicy::new(&names(&["b.test"]), &[]).digest();
    let a_addr = r.proxies.addr_of(&a).unwrap();
    let b_addr = r.proxies.addr_of(&b).unwrap();
    let b_exited = r.proxies.exit_flag(&b).unwrap();
    assert!(!b_exited.load(AtomicOrdering::SeqCst));
    r.proxies
        .sync_from_grants(&[grant(&["a.test"], None)])
        .unwrap();
    assert_eq!(
        r.proxies.addr_of(&a),
        Some(a_addr),
        "a surviving policy keeps its listener"
    );
    assert_eq!(r.proxies.addr_of(&b), None);
    // Retirement is proven by the listener thread having exited, not by
    // connecting to a freed ephemeral port another parallel test may have
    // rebound. `b_addr` is kept only to show the port was a real one.
    wait_until("the retired listener thread to exit", || {
        b_exited.load(AtomicOrdering::SeqCst)
    });
    assert_ne!(b_addr.port(), 0);
}

/// A spawner that the OS "refuses" for the calls `fail(call_index)` selects.
fn refusing_spawner(fail: impl Fn(usize) -> bool + Send + Sync + 'static) -> Arc<Spawner> {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    Arc::new(move |job| {
        let n = calls.fetch_add(1, AtomicOrdering::SeqCst);
        if fail(n) {
            Err(std::io::Error::from_raw_os_error(libc::EAGAIN))
        } else {
            os_spawn(job)
        }
    })
}

/// A proxy for `a.test` (mapped to a live loopback upstream answering
/// "pong") whose worker threads come from `spawn`.
fn proxy_with_spawner(spawn: Arc<Spawner>) -> (PolicyProxy, Rig) {
    let r = rig();
    let (ua, _seen) = upstream("pong");
    r.resolver.set("a.test", vec![vec!["8.8.8.8"]]);
    r.dialer
        .map
        .lock()
        .unwrap()
        .insert("8.8.8.8".parse().unwrap(), ua);
    let env = EgressEnv {
        resolver: r.resolver.clone(),
        dialer: r.dialer.clone(),
        sink: r.sink.clone(),
    };
    let proxy = PolicyProxy::start_with_spawner(
        LOOP,
        EgressPolicy::new(&names(&["a.test"]), &[]),
        env,
        spawn,
    )
    .unwrap();
    (proxy, r)
}

#[test]
fn a_refused_worker_thread_is_answered_with_a_503_and_the_proxy_keeps_accepting() {
    // The first worker thread is refused, every later one is granted.
    let (proxy, _r) = proxy_with_spawner(refusing_spawner(|n| n == 0));
    let first = roundtrip(
        proxy.addr(),
        "CONNECT a.test:443 HTTP/1.1\r\nHost: a.test:443\r\n\r\n",
    );
    assert!(
        first.starts_with("HTTP/1.1 503 "),
        "a refused worker thread must be answered, got {first:?}"
    );
    // The accept thread survived: the next connection is served end to end.
    let second = connect(proxy.addr(), "a.test", "a.test");
    assert!(second.contains("pong"), "{second:?}");
}

#[test]
fn a_tunnel_is_carried_to_the_upstream_answer_when_the_relay_thread_is_refused() {
    // The per-connection worker is granted (call 0); the relay's second
    // thread (every later call) is refused, so the tunnel runs on one thread.
    let (proxy, _r) = proxy_with_spawner(refusing_spawner(|n| n >= 1));
    let out = connect(proxy.addr(), "a.test", "a.test");
    assert!(
        out.contains("200 Connection Established") && out.contains("pong"),
        "a tunnel acknowledged with 200 must still reach the upstream answer: {out:?}"
    );
}
