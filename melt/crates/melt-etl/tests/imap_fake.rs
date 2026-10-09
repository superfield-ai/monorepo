//! The IMAP adapter against a fake server that speaks the protocol over a real socket. The fake can be told to
//! misbehave in the ways a real server does, which a real server cannot be told to do on demand.

use melt_core::Redacted;
use melt_etl::imap::{ImapConfig, ImapSource, ImapTls};
use melt_etl::{Cursor, Fetched, Source, SourceError};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const USER: &str = "ada";
const PASS: &str = "s3cr\"et\\pw";

#[derive(Default)]
struct Mailbox {
    uidvalidity: u64,
    /// (uid, raw bytes). Bytes for `generated` mailboxes are made on demand.
    messages: Vec<(u64, Vec<u8>)>,
    uidnext: u64,
    /// Close the connection when this many FETCH commands have been answered in one session.
    drop_after_fetches: Option<usize>,
    /// UIDs that SEARCH lists but FETCH returns nothing for, as if expunged in between.
    vanished: Vec<u64>,
    /// Make SEARCH answer with a UID outside the requested range.
    search_lies: bool,
    login_disabled: bool,
    status_looks_like_literal: bool,
    uid_after_body: bool,
    long_line: bool,
    search_unsorted: bool,
    stray_fetch: bool,
    same_uid_flags: bool,
    quoted_fetch: bool,
    flood: bool,
    no_uidnext: bool,
    uidnext_override: Option<u64>,
    greeting: Option<String>,
    /// Answer UID SEARCH or UID FETCH with a tagged NO.
    search_no: bool,
    fetch_no: bool,
    /// The arguments of every UID FETCH, to check what was asked for.
    fetch_requests: Vec<String>,
    log: Vec<String>,
    connections: usize,
}

struct Fake {
    port: u16,
    state: Arc<Mutex<Mailbox>>,
}

fn serve<S: Read + Write>(state: Arc<Mutex<Mailbox>>, stream: S) {
    let mut reader = BufReader::new(stream);
    let mut fetches = 0usize;
    state.lock().unwrap().connections += 1;
    let greeting = state
        .lock()
        .unwrap()
        .greeting
        .clone()
        .unwrap_or_else(|| "* OK fake IMAP ready".into());
    let _ = reader
        .get_mut()
        .write_all(format!("{greeting}\r\n").as_bytes());
    let mut authed = false;
    let mut selected = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end().to_string();
        let out = reader.get_mut();
        let mut parts = line.splitn(3, ' ');
        let (tag, cmd) = (
            parts.next().unwrap_or("").to_string(),
            parts.next().unwrap_or("").to_ascii_uppercase(),
        );
        let rest = parts.next().unwrap_or("").to_string();
        let logged = if cmd == "LOGIN" {
            "LOGIN [redacted]".to_string()
        } else {
            format!("{cmd} {rest}")
        };
        let mut st = state.lock().unwrap();
        st.log.push(logged.trim().to_string());
        match cmd.as_str() {
            "CAPABILITY" => {
                if st.status_looks_like_literal {
                    let _ = out.write_all(b"* OK status ends with {7}\r\n");
                }
                let extra = if st.login_disabled {
                    " LOGINDISABLED"
                } else {
                    ""
                };
                let _ = write!(out, "* CAPABILITY IMAP4rev1{extra}\r\n{tag} OK done\r\n");
            }
            "LOGIN" if st.login_disabled => {
                let _ = write!(out, "{tag} NO [PRIVACYREQUIRED] LOGIN is disabled\r\n");
            }
            "LOGIN" => {
                let want = format!(
                    "\"{USER}\" \"{}\"",
                    PASS.replace('\\', "\\\\").replace('"', "\\\"")
                );
                if rest == want {
                    authed = true;
                    let _ = write!(out, "{tag} OK logged in\r\n");
                } else {
                    let _ = write!(out, "{tag} NO [AUTHENTICATIONFAILED] bad credentials\r\n");
                }
            }
            "EXAMINE" if authed && rest == "\"INBOX\"" => {
                selected = true;
                if st.flood {
                    for _ in 0..100_001 {
                        let _ = out.write_all(b"* OK note\r\n");
                    }
                }
                let next = if st.no_uidnext {
                    String::new()
                } else {
                    format!(
                        "* OK [UIDNEXT {}] next\r\n",
                        st.uidnext_override.unwrap_or(st.uidnext)
                    )
                };
                let _ = write!(
                    out,
                    "* {} EXISTS\r\n* OK [UIDVALIDITY {}] valid\r\n{next}{tag} OK [READ-ONLY] done\r\n",
                    st.messages.len(),
                    st.uidvalidity,
                );
            }
            "UID" if authed && selected => {
                let mut sub = rest.splitn(2, ' ');
                let (verb, args) = (
                    sub.next().unwrap_or("").to_ascii_uppercase(),
                    sub.next().unwrap_or(""),
                );
                if verb == "SEARCH" && st.search_no {
                    let _ = write!(out, "{tag} NO search failed\r\n");
                } else if verb == "SEARCH" {
                    let range = args.trim_start_matches("UID ").to_string();
                    let (lo, hi) = range.split_once(':').unwrap_or(("0", "0"));
                    let (lo, hi): (u64, u64) = (lo.parse().unwrap_or(0), hi.parse().unwrap_or(0));
                    let mut hits: Vec<String> = st
                        .messages
                        .iter()
                        .filter(|(u, _)| *u >= lo && *u <= hi)
                        .map(|(u, _)| u.to_string())
                        .collect();
                    if st.search_lies {
                        hits.push((hi + 1000).to_string());
                    }
                    if st.search_unsorted {
                        hits.reverse();
                        let again = hits.clone();
                        hits.extend(again);
                    }
                    let _ = write!(out, "* SEARCH {}\r\n{tag} OK done\r\n", hits.join(" "));
                } else if verb == "FETCH" {
                    fetches += 1;
                    let (set, items) = args.split_once(' ').unwrap_or((args, ""));
                    let uids: Vec<u64> = set.split(',').filter_map(|u| u.parse().ok()).collect();
                    st.fetch_requests.push(args.to_string());
                    if st.fetch_no {
                        let _ = write!(out, "{tag} NO fetch failed\r\n");
                        continue;
                    }
                    if st.drop_after_fetches.is_some_and(|n| fetches > n) {
                        return; // the connection dies mid-batch
                    }
                    if st.long_line {
                        let _ = out.write_all(&vec![b'x'; 1_000_000]);
                        return;
                    }
                    if st.stray_fetch {
                        let _ = out.write_all(b"* 9 FETCH (UID 999 FLAGS (\\Seen))\r\n");
                    }
                    let wants_body = items.contains("BODY.PEEK[]");
                    for uid in uids {
                        if st.same_uid_flags {
                            let _ = write!(out, "* 1 FETCH (UID {uid} FLAGS (\\Seen))\r\n");
                        }
                        if st.vanished.contains(&uid) {
                            continue;
                        }
                        let Some((_, raw)) = st.messages.iter().find(|(u, _)| *u == uid) else {
                            continue;
                        };
                        if !wants_body {
                            let _ =
                                write!(out, "* 1 FETCH (UID {uid} RFC822.SIZE {})\r\n", raw.len());
                            continue;
                        }
                        if st.quoted_fetch {
                            let quoted = String::from_utf8_lossy(raw)
                                .replace('\\', "\\\\")
                                .replace('"', "\\\"");
                            let _ = write!(out, "* 1 FETCH (UID {uid} BODY[] \"{quoted}\")\r\n");
                            continue;
                        }
                        let mut resp = Vec::new();
                        if st.uid_after_body {
                            resp.extend_from_slice(
                                format!("* 1 FETCH (BODY[] {{{}}}\r\n", raw.len()).as_bytes(),
                            );
                            resp.extend_from_slice(raw);
                            resp.extend_from_slice(format!(" UID {uid})\r\n").as_bytes());
                        } else {
                            resp.extend_from_slice(
                                format!("* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n", raw.len())
                                    .as_bytes(),
                            );
                            resp.extend_from_slice(raw);
                            resp.extend_from_slice(b")\r\n");
                        }
                        let _ = out.write_all(&resp);
                    }
                    let _ = write!(out, "{tag} OK done\r\n");
                } else {
                    let _ = write!(out, "{tag} BAD unknown UID command\r\n");
                }
            }
            "NOOP" => {
                let _ = write!(out, "{tag} OK\r\n");
            }
            "LOGOUT" => {
                let _ = write!(out, "* BYE\r\n{tag} OK bye\r\n");
                return;
            }
            // Anything that is not a UID command for search or fetch, including sequence-number FETCH and STORE, is refused.
            _ => {
                let _ = write!(out, "{tag} BAD command not allowed here\r\n");
            }
        }
    }
}

impl Fake {
    fn start(uidvalidity: u64, messages: Vec<(u64, Vec<u8>)>) -> Fake {
        Fake::start_with(uidvalidity, messages, None)
    }

    /// The same fake behind TLS, with the given server identity.
    fn start_tls(uidvalidity: u64, messages: Vec<(u64, Vec<u8>)>, certs: &Certs) -> Fake {
        let chain = CertificateDer::pem_slice_iter(&certs.leaf)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_slice(&certs.key).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        Fake::start_with(uidvalidity, messages, Some(Arc::new(config)))
    }

    fn start_with(
        uidvalidity: u64,
        messages: Vec<(u64, Vec<u8>)>,
        tls: Option<Arc<ServerConfig>>,
    ) -> Fake {
        let uidnext = messages.iter().map(|(u, _)| *u).max().unwrap_or(0) + 1;
        let state = Arc::new(Mutex::new(Mailbox {
            uidvalidity,
            messages,
            uidnext,
            ..Default::default()
        }));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let st = state.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let st = st.clone();
                let _ = conn.set_read_timeout(Some(Duration::from_secs(30)));
                // `write!` sends each piece of a response separately, and Nagle would hold all but the first.
                let _ = conn.set_nodelay(true);
                match &tls {
                    None => {
                        std::thread::spawn(move || serve(st, conn));
                    }
                    Some(config) => {
                        let Ok(session) = ServerConnection::new(config.clone()) else {
                            continue;
                        };
                        std::thread::spawn(move || serve(st, StreamOwned::new(session, conn)));
                    }
                }
            }
        });
        Fake { port, state }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Mailbox) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    fn source(&self) -> ImapSource {
        ImapSource::new(ImapConfig {
            account: "acct-7".into(),
            host: "127.0.0.1".into(),
            port: self.port,
            user: USER.into(),
            password: Redacted::new(PASS.into()),
            mailbox: "INBOX".into(),
            timeout: Duration::from_secs(10),
            max_message_bytes: 1024,
        })
        .unwrap()
    }
}

fn msgs(uids: &[u64]) -> Vec<(u64, Vec<u8>)> {
    uids.iter()
        .map(|u| {
            (
                *u,
                format!("Subject: m{u}\r\n\r\nbody {u}\r\n").into_bytes(),
            )
        })
        .collect()
}

fn ok(f: &Fetched) -> (&str, i64, &[u8]) {
    match f {
        Fetched::Ok(i) => (i.id.as_str(), i.cursor.position, i.payload.as_slice()),
        other => panic!("expected an item, got {other:?}"),
    }
}

#[test]
fn identity_is_uidvalidity_and_the_stream_key_names_account_and_mailbox() {
    let fake = Fake::start(3857529045, msgs(&[1]));
    let mut s = fake.source();
    assert_eq!(s.identity().unwrap(), "3857529045");
    assert_eq!(s.key(), "imap:acct-7:INBOX");
}

#[test]
fn the_fake_requires_the_requested_mailbox_to_be_examined() {
    let fake = Fake::start(7, msgs(&[1]));
    let mut wrong = ImapSource::new(ImapConfig {
        account: "acct-7".into(),
        host: "127.0.0.1".into(),
        port: fake.port,
        user: USER.into(),
        password: Redacted::new(PASS.into()),
        mailbox: "OTHER".into(),
        timeout: Duration::from_secs(10),
        max_message_bytes: 1024,
    })
    .unwrap();
    assert!(wrong.identity().is_err());

    let mut stream = TcpStream::connect(("127.0.0.1", fake.port)).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    write!(
        stream,
        "m1 LOGIN \"{USER}\" \"{}\"\r\n",
        PASS.replace('\\', "\\\\").replace('"', "\\\"")
    )
    .unwrap();
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("m1 OK"), "{line}");
    stream.write_all(b"m2 UID SEARCH UID 1:1\r\n").unwrap();
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("m2 BAD"), "{line}");
}

#[test]
fn messages_come_back_in_uid_order_after_the_cursor_with_their_exact_bytes() {
    let fake = Fake::start(7, msgs(&[3, 4, 9, 10, 20]));
    let mut s = fake.source();
    s.identity().unwrap();
    let first = s.fetch_after(Cursor::START, 3).unwrap();
    let got: Vec<_> = first.iter().map(ok).collect();
    assert_eq!(got.iter().map(|g| g.1).collect::<Vec<_>>(), vec![3, 4, 9]);
    assert_eq!(got[0].0, "7:3");
    assert_eq!(got[0].2, b"Subject: m3\r\n\r\nbody 3\r\n");
    let rest = s.fetch_after(Cursor::new(9, 0), 10).unwrap();
    assert_eq!(
        rest.iter().map(|f| f.cursor().position).collect::<Vec<_>>(),
        vec![10, 20]
    );
    assert!(s.fetch_after(Cursor::new(20, 0), 10).unwrap().is_empty());
}

#[test]
fn a_message_that_looks_like_protocol_lands_untouched() {
    let nasty =
        b"A1 OK done\r\n* BYE gone\r\n.\r\nm1 OK [READ-ONLY]\r\n\x00\xff\xfe binary \r\n)\r\n"
            .to_vec();
    let fake = Fake::start(7, vec![(1, nasty.clone()), (2, b"second".to_vec())]);
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(ok(&got[0]).2, nasty.as_slice());
    assert_eq!(ok(&got[1]).2, b"second");
}

#[test]
fn a_malformed_message_lands_as_raw_bytes_and_the_cursor_moves_past_it() {
    let broken =
        b"Content-Type: multipart/mixed; boundary=\r\n\r\n--\r\n=?utf-8?B?!!!not base64\r\n"
            .to_vec();
    let fake = Fake::start(7, vec![(1, broken.clone()), (2, b"fine".to_vec())]);
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!((ok(&got[0]).2, ok(&got[1]).1), (broken.as_slice(), 2));
}

#[test]
fn two_messages_with_one_message_id_are_two_items() {
    let a = b"Message-ID: <same@x>\r\n\r\none".to_vec();
    let b = b"Message-ID: <same@x>\r\n\r\ntwo".to_vec();
    let fake = Fake::start(7, vec![(1, a), (2, b)]);
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!((got[0].id(), got[1].id()), ("7:1", "7:2"));
}

#[test]
fn only_uid_commands_read_only_are_ever_sent() {
    let fake = Fake::start(7, msgs(&[1, 2, 3]));
    let mut s = fake.source();
    s.identity().unwrap();
    s.fetch_after(Cursor::START, 10).unwrap();
    s.enumerate_after(Cursor::START, 10).unwrap();
    for log in [s.command_log(), fake.with(|m| m.log.clone())] {
        assert!(!log.is_empty());
        for c in &log {
            let ok = c.starts_with("CAPABILITY")
                || c.starts_with("LOGIN")
                || c.starts_with("EXAMINE ")
                || c.starts_with("UID SEARCH UID ")
                || c.starts_with("UID FETCH ");
            assert!(ok, "unexpected command {c:?}");
            assert!(
                !c.starts_with("SELECT") && !c.contains("STORE") && !c.contains("* "),
                "{c}"
            );
        }
        assert!(log.iter().any(|c| c.contains("BODY.PEEK[]")), "{log:?}");
        assert!(
            !log.iter().any(|c| c.contains("s3cr")),
            "the password is never logged: {log:?}"
        );
    }
}

#[test]
fn a_backlog_of_ten_thousand_is_read_in_bounded_windows() {
    let uids: Vec<u64> = (1..=10_000).collect();
    let fake = Fake::start(
        7,
        uids.iter()
            .map(|u| (*u, format!("m{u}").into_bytes()))
            .collect(),
    );
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 100).unwrap();
    assert_eq!(got.len(), 100);
    let log = fake.with(|m| m.log.clone());
    let searches: Vec<&String> = log.iter().filter(|c| c.starts_with("UID SEARCH")).collect();
    assert!(!searches.is_empty());
    for c in &searches {
        let range = c.trim_start_matches("UID SEARCH UID ");
        let (lo, hi) = range.split_once(':').unwrap();
        assert_ne!(hi, "*", "open-ended search: {c}");
        let width = hi.parse::<u64>().unwrap() - lo.parse::<u64>().unwrap() + 1;
        assert!(width <= 100, "search wider than the batch: {c}");
    }
    assert_eq!(
        log.iter()
            .filter(|c| c.starts_with("UID FETCH") && c.contains("BODY.PEEK[]"))
            .count(),
        100
    );
    assert_eq!(
        log.iter().filter(|c| c.contains("RFC822.SIZE")).count(),
        1,
        "one size request covers the batch"
    );
    // The cursor moves to the last UID read, and the next batch starts right after it.
    let next = s.fetch_after(Cursor::new(100, 0), 100).unwrap();
    assert_eq!((next[0].cursor().position, next.len()), (101, 100));
}

#[test]
fn a_sparse_mailbox_is_crossed_by_doubling_windows_and_never_stops_at_a_gap() {
    let fake = Fake::start(7, msgs(&[1, 5_000, 9_000, 30_000]));
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 3).unwrap();
    assert_eq!(
        got.iter().map(|f| f.cursor().position).collect::<Vec<_>>(),
        vec![1, 5_000, 9_000]
    );
    let searches = fake.with(|m| m.log.iter().filter(|c| c.starts_with("UID SEARCH")).count());
    assert!(
        searches <= 20,
        "{searches} searches, so the window did not grow"
    );
    // The last message sits behind a gap of 21 thousand UIDs and a small batch. It must still be found.
    let tail = s.fetch_after(Cursor::new(9_000, 0), 3).unwrap();
    assert_eq!(
        tail.iter().map(|f| f.cursor().position).collect::<Vec<_>>(),
        vec![30_000]
    );
}

#[test]
fn one_far_message_behind_a_million_expunged_uids_is_still_found() {
    let fake = Fake::start(7, msgs(&[1_000_000]));
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 3).unwrap();
    assert_eq!(
        got.iter().map(|f| f.cursor().position).collect::<Vec<_>>(),
        vec![1_000_000]
    );
    let log = fake.with(|m| m.log.clone());
    let searches: Vec<&String> = log.iter().filter(|c| c.starts_with("UID SEARCH")).collect();
    assert!(searches.len() <= 300, "{}", searches.len());
    assert!(
        searches.iter().all(|c| !c.contains(":*")),
        "an open-ended search was sent"
    );
}

#[test]
fn a_dense_search_after_a_long_gap_stays_under_the_line_limit() {
    let uids: Vec<u64> = (12_700..=20_000).collect();
    let fake = Fake::start(7, msgs(&uids));
    let mut source = fake.source();
    source.identity().unwrap();
    let got = source.fetch_after(Cursor::START, 1).unwrap();
    assert_eq!(got[0].cursor().position, 12_700);
}

#[test]
fn a_changed_uidvalidity_during_a_run_is_a_contract_break_and_the_next_run_sees_the_new_epoch() {
    let fake = Fake::start(7, msgs(&[1, 2]));
    let mut s = fake.source();
    assert_eq!(s.identity().unwrap(), "7");
    fake.with(|m| m.uidvalidity = 8);
    let e = s.fetch_after(Cursor::START, 10).unwrap_err();
    assert!(
        matches!(&e, SourceError::Contract(m) if m.contains("UIDVALIDITY changed")),
        "{e}"
    );
    assert_eq!(s.identity().unwrap(), "8", "a new run reads the new epoch");
    assert_eq!(s.fetch_after(Cursor::START, 10).unwrap().len(), 2);
}

#[test]
fn a_connection_that_drops_mid_batch_fails_the_batch_and_the_next_call_reconnects_and_returns_everything(
) {
    let fake = Fake::start(7, msgs(&[1, 2, 3, 4, 5]));
    let mut s = fake.source();
    s.identity().unwrap();
    fake.with(|m| m.drop_after_fetches = Some(2));
    let e = s.fetch_after(Cursor::START, 10).unwrap_err();
    assert!(matches!(e, SourceError::Unavailable(_)), "{e}");
    fake.with(|m| m.drop_after_fetches = None);
    let before = fake.with(|m| m.connections);
    let got = s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(got.len(), 5, "nothing is skipped after a drop");
    assert!(
        fake.with(|m| m.connections) > before,
        "a new connection was made"
    );
}

#[test]
fn a_message_expunged_between_search_and_fetch_is_left_out_without_stopping_the_batch() {
    let fake = Fake::start(7, msgs(&[1, 2, 3]));
    fake.with(|m| m.vanished = vec![2]);
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(
        got.iter().map(|f| f.cursor().position).collect::<Vec<_>>(),
        vec![1, 3]
    );
}

#[test]
fn an_oversize_message_is_a_bad_item_and_the_stream_stays_in_step() {
    let big = vec![b'x'; 5000];
    let fake = Fake::start(
        7,
        vec![(1, b"small".to_vec()), (2, big), (3, b"after".to_vec())],
    );
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(got.len(), 3);
    assert_eq!(ok(&got[0]).2, b"small");
    assert!(
        matches!(&got[1], Fetched::Bad { reason, raw: None, .. } if reason.contains("over the limit")),
        "{:?}",
        got[1]
    );
    assert_eq!(
        ok(&got[2]).2,
        b"after",
        "the big literal was skipped cleanly"
    );
    // Sizes came first, and the big message's body was never asked for.
    let asked = fake.with(|m| m.fetch_requests.clone());
    assert_eq!(asked[0], "1,2,3 (UID RFC822.SIZE)");
    assert_eq!(asked[1..], ["1 (UID BODY.PEEK[])", "3 (UID BODY.PEEK[])"]);
    let Fetched::Bad { reason, .. } = &got[1] else {
        unreachable!()
    };
    assert!(reason.contains("5000 bytes"), "{reason}");
}

#[test]
fn a_server_that_lists_a_uid_outside_the_range_is_not_believed() {
    let fake = Fake::start(7, msgs(&[1, 2]));
    fake.with(|m| m.search_lies = true);
    let mut s = fake.source();
    s.identity().unwrap();
    let e = s.fetch_after(Cursor::START, 10).unwrap_err();
    assert!(
        matches!(&e, SourceError::Unavailable(m) if m.contains("outside the range")),
        "{e}"
    );
}

#[test]
fn the_uid_may_come_before_or_after_the_body_in_a_fetch_response() {
    let fake = Fake::start(7, msgs(&[1, 2]));
    fake.with(|m| m.uid_after_body = true);
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(ok(&got[1]).2, b"Subject: m2\r\n\r\nbody 2\r\n");
}

#[test]
fn bad_credentials_fail_without_leaking_the_password() {
    let fake = Fake::start(7, msgs(&[1]));
    let mut cfg = ImapConfig {
        account: "a".into(),
        host: "127.0.0.1".into(),
        port: fake.port,
        user: USER.into(),
        password: Redacted::new("wrong-password-value".into()),
        mailbox: "INBOX".into(),
        timeout: Duration::from_secs(10),
        max_message_bytes: 1024,
    };
    let mut s = ImapSource::new(ImapConfig {
        password: Redacted::new("wrong-password-value".into()),
        ..take(&mut cfg)
    })
    .unwrap();
    let e = s.identity().unwrap_err().to_string();
    assert!(
        e.contains("AUTHENTICATIONFAILED") || e.contains("bad credentials"),
        "{e}"
    );
    assert!(!e.contains("wrong-password-value"));
    assert!(!s
        .command_log()
        .iter()
        .any(|c| c.contains("wrong-password-value")));
}

fn take(c: &mut ImapConfig) -> ImapConfig {
    ImapConfig {
        account: c.account.clone(),
        host: c.host.clone(),
        port: c.port,
        user: c.user.clone(),
        password: Redacted::new(String::new()),
        mailbox: c.mailbox.clone(),
        timeout: c.timeout,
        max_message_bytes: c.max_message_bytes,
    }
}

#[test]
fn a_server_that_disables_login_is_refused() {
    // Listed in the greeting: refused before the password is sent.
    let fake = Fake::start(7, msgs(&[1]));
    fake.with(|m| {
        m.login_disabled = true;
        m.greeting = Some("* OK [CAPABILITY IMAP4rev1 LOGINDISABLED] ready".into());
    });
    let mut s = fake.source();
    let e = s.identity().unwrap_err().to_string();
    assert!(e.contains("disables LOGIN"), "{e}");
    assert!(
        !fake.with(|m| m.log.iter().any(|c| c.starts_with("LOGIN"))),
        "no password was sent"
    );
    // Listed only in a CAPABILITY answer: the server refuses the LOGIN, and that is a clean failure.
    let fake = Fake::start(7, msgs(&[1]));
    fake.with(|m| m.login_disabled = true);
    let e = fake.source().identity().unwrap_err().to_string();
    assert!(
        e.contains("login refused") && e.contains("PRIVACYREQUIRED"),
        "{e}"
    );
}

#[test]
fn status_text_ending_in_braces_is_not_read_as_a_literal() {
    let fake = Fake::start(7, msgs(&[1]));
    fake.with(|m| m.status_looks_like_literal = true);
    let mut source = fake.source();
    assert_eq!(source.identity().unwrap(), "7");
}

#[test]
fn a_response_line_without_an_end_is_cut_off_at_the_limit() {
    let fake = Fake::start(7, msgs(&[1]));
    let mut s = fake.source();
    s.identity().unwrap();
    fake.with(|m| m.long_line = true);
    let e = s.fetch_after(Cursor::START, 10).unwrap_err();
    assert!(
        matches!(&e, SourceError::Unavailable(m) if m.contains("more than") && m.contains("one command")),
        "{e}"
    );
}

#[test]
fn enumeration_lists_ids_and_cursors_without_fetching_bodies() {
    let fake = Fake::start(7, msgs(&[2, 4, 6]));
    let mut s = fake.source();
    s.identity().unwrap();
    let ids = s.enumerate_after(Cursor::new(2, 0), 10).unwrap();
    assert_eq!(
        ids,
        vec![
            ("7:4".to_string(), Cursor::new(4, 0)),
            ("7:6".to_string(), Cursor::new(6, 0))
        ]
    );
    assert!(!fake.with(|m| m.log.iter().any(|c| c.starts_with("UID FETCH"))));
}

#[test]
fn an_unreadable_body_stays_readable_when_the_server_sends_no_literal() {
    // A reader that hits EOF mid-literal must fail the batch, not hang or return a short message.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Some(conn) = listener.incoming().flatten().next() {
            let mut out = conn.try_clone().unwrap();
            let mut reader = BufReader::new(conn);
            let _ = out.write_all(b"* OK hi\r\n");
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let tag = line.split(' ').next().unwrap_or("").to_string();
                if line.contains("UID FETCH") {
                    let _ = write!(out, "* 1 FETCH (UID 1 BODY[] {{500}}\r\nshort");
                    return; // closes with 495 bytes still owed
                } else if line.contains("UID SEARCH") {
                    let _ = write!(out, "* SEARCH 1\r\n{tag} OK\r\n");
                } else if line.contains("EXAMINE") {
                    let _ = write!(
                        out,
                        "* OK [UIDVALIDITY 5]\r\n* OK [UIDNEXT 2]\r\n{tag} OK\r\n"
                    );
                } else {
                    let _ = write!(out, "{tag} OK\r\n");
                }
            }
        }
    });
    let mut s = ImapSource::new(ImapConfig {
        account: "a".into(),
        host: "127.0.0.1".into(),
        port,
        user: "u".into(),
        password: Redacted::new("p".into()),
        mailbox: "INBOX".into(),
        timeout: Duration::from_secs(5),
        max_message_bytes: 4096,
    })
    .unwrap();
    s.identity().unwrap();
    let e = s.fetch_after(Cursor::START, 10).unwrap_err();
    assert!(matches!(e, SourceError::Unavailable(_)), "{e}");
}

#[test]
fn search_results_are_returned_ascending_and_without_repeats_whatever_order_the_server_used() {
    let fake = Fake::start(7, msgs(&[1, 2, 3, 4]));
    fake.with(|m| m.search_unsorted = true);
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(
        got.iter().map(|f| f.cursor().position).collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
}

#[test]
fn a_fetch_response_for_another_uid_is_ignored() {
    let fake = Fake::start(7, msgs(&[1, 2]));
    fake.with(|m| m.stray_fetch = true);
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(ok(&got[0]).2, b"Subject: m1\r\n\r\nbody 1\r\n");
}

#[test]
fn a_flags_update_for_the_requested_uid_does_not_hide_the_body() {
    let fake = Fake::start(7, msgs(&[1]));
    fake.with(|m| m.same_uid_flags = true);
    let mut source = fake.source();
    source.identity().unwrap();
    let fetched = source.fetch_after(Cursor::START, 1).unwrap();
    assert_eq!(ok(&fetched[0]).2, b"Subject: m1\r\n\r\nbody 1\r\n");
}

#[test]
fn a_quoted_body_is_ingested() {
    // imap-proto keeps the backslash escapes of a quoted string, so this body has none. A quoted string cannot hold
    // CR or LF, so no real message (header, blank line, body) can arrive quoted.
    let raw = b"quoted mail text".to_vec();
    let fake = Fake::start(7, vec![(1, raw.clone())]);
    fake.with(|m| m.quoted_fetch = true);
    let mut source = fake.source();
    source.identity().unwrap();
    let fetched = source.fetch_after(Cursor::START, 1).unwrap();
    assert_eq!(ok(&fetched[0]).2, raw.as_slice());
}

#[test]
fn identity_always_opens_a_fresh_connection_so_the_epoch_is_read_at_the_start_of_a_run() {
    let fake = Fake::start(7, msgs(&[1]));
    let mut s = fake.source();
    s.identity().unwrap();
    s.identity().unwrap();
    assert_eq!(fake.with(|m| m.connections), 2);
    // A fetch after that reuses the connection.
    s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(fake.with(|m| m.connections), 2);
}

#[test]
fn any_failed_batch_drops_the_connection_even_when_it_was_a_protocol_error_not_an_io_error() {
    let fake = Fake::start(7, msgs(&[1, 2]));
    let mut s = fake.source();
    s.identity().unwrap();
    fake.with(|m| m.search_lies = true);
    assert!(s.fetch_after(Cursor::START, 10).is_err());
    fake.with(|m| m.search_lies = false);
    let before = fake.with(|m| m.connections);
    assert_eq!(s.fetch_after(Cursor::START, 10).unwrap().len(), 2);
    assert_eq!(
        fake.with(|m| m.connections),
        before + 1,
        "a failed batch means a fresh connection"
    );
}

#[test]
fn a_greeting_that_is_not_ok_is_refused() {
    for greeting in [
        "* NO server busy",
        "* BYE go away",
        "* PREAUTH ready",
        "garbage",
    ] {
        let fake = Fake::start(7, msgs(&[1]));
        fake.with(|m| m.greeting = Some(greeting.into()));
        let mut s = fake.source();
        let e = s.identity().unwrap_err().to_string();
        assert!(e.contains("greet"), "{greeting}: {e}");
        assert!(
            !fake.with(|m| m.log.iter().any(|c| c.starts_with("LOGIN"))),
            "no login after {greeting}"
        );
    }
}

#[test]
fn a_flood_of_untagged_lines_is_cut_off() {
    let fake = Fake::start(7, msgs(&[1]));
    fake.with(|m| m.flood = true);
    let mut s = fake.source();
    let e = s.identity().unwrap_err().to_string();
    assert!(e.contains("more than") && e.contains("one command"), "{e}");
}

#[test]
fn a_mailbox_without_uidnext_or_with_an_impossible_one_is_refused() {
    let fake = Fake::start(7, msgs(&[1]));
    fake.with(|m| m.no_uidnext = true);
    assert!(fake
        .source()
        .identity()
        .unwrap_err()
        .to_string()
        .contains("UIDNEXT"));
    fake.with(|m| {
        m.no_uidnext = false;
        m.uidnext_override = Some(1 << 40);
    });
    assert!(fake
        .source()
        .identity()
        .unwrap_err()
        .to_string()
        .contains("32 bit"));
    fake.with(|m| m.uidnext_override = Some(1 << 32));
    assert!(fake.source().identity().is_err());
    // The largest 32 bit value is fine.
    fake.with(|m| m.uidnext_override = Some(u64::from(u32::MAX)));
    assert!(fake.source().identity().is_ok());
}

#[test]
fn a_window_that_doubles_past_the_batch_still_returns_no_more_than_the_batch() {
    let uids: Vec<u64> = (1000..=1010).collect();
    let fake = Fake::start(7, msgs(&uids));
    let mut s = fake.source();
    s.identity().unwrap();
    let got = s.fetch_after(Cursor::START, 3).unwrap();
    assert_eq!(
        got.iter().map(|f| f.cursor().position).collect::<Vec<_>>(),
        vec![1000, 1001, 1002]
    );
}

#[test]
fn a_search_answered_with_no_fails_the_batch_and_is_never_read_as_empty() {
    // async-imap's own uid_search drops the tagged status, so a NO would look like an empty window. Here it must fail.
    let fake = Fake::start(7, msgs(&[1, 2]));
    fake.with(|m| m.search_no = true);
    let mut s = fake.source();
    s.identity().unwrap();
    let e = s.fetch_after(Cursor::START, 10).unwrap_err();
    assert!(
        matches!(&e, SourceError::Unavailable(m) if m.contains("search failed")),
        "{e}"
    );
    assert!(s.enumerate_after(Cursor::START, 10).is_err());
}

#[test]
fn a_fetch_answered_with_no_fails_the_batch_and_never_skips_the_message() {
    // A NO is not "expunged". Treating it so would move the cursor past mail that was never read.
    let fake = Fake::start(7, msgs(&[1, 2]));
    fake.with(|m| m.fetch_no = true);
    let mut s = fake.source();
    s.identity().unwrap();
    let e = s.fetch_after(Cursor::START, 10).unwrap_err();
    assert!(
        matches!(&e, SourceError::Unavailable(m) if m.contains("fetch failed")),
        "{e}"
    );
    fake.with(|m| m.fetch_no = false);
    assert_eq!(s.fetch_after(Cursor::START, 10).unwrap().len(), 2);
}

fn tls_config(port: u16, password: &str) -> ImapConfig {
    ImapConfig {
        account: "acct-7".into(),
        host: "127.0.0.1".into(),
        port,
        user: USER.into(),
        password: Redacted::new(password.into()),
        mailbox: "INBOX".into(),
        timeout: Duration::from_secs(10),
        max_message_bytes: 1024,
    }
}

#[test]
fn a_tls_login_reads_mail_and_a_wrong_password_over_tls_is_refused() {
    let certs = make_certs();
    let fake = Fake::start_tls(7, msgs(&[3, 9]), &certs);
    let trust = ImapTls::from_ca_pem(&certs.ca).unwrap();
    let mut s = ImapSource::with_tls(tls_config(fake.port, PASS), trust.clone()).unwrap();
    assert_eq!(s.identity().unwrap(), "7");
    let got = s.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(
        got.iter().map(|f| f.cursor().position).collect::<Vec<_>>(),
        vec![3, 9]
    );
    assert_eq!(ok(&got[0]).2, b"Subject: m3\r\n\r\nbody 3\r\n");
    assert!(fake.with(|m| m.log.iter().any(|c| c.starts_with("LOGIN"))));

    let mut bad =
        ImapSource::with_tls(tls_config(fake.port, "wrong-password-value"), trust).unwrap();
    let e = bad.identity().unwrap_err().to_string();
    assert!(
        e.contains("login refused") && e.contains("bad credentials"),
        "{e}"
    );
    assert!(!e.contains("wrong-password-value"));
}

#[test]
fn a_server_from_another_authority_or_for_another_name_is_refused_before_the_password_is_sent() {
    let certs = make_certs();
    let other = make_certs();
    let fake = Fake::start_tls(7, msgs(&[1]), &certs);
    let mut impostor = ImapSource::with_tls(
        tls_config(fake.port, PASS),
        ImapTls::from_ca_pem(&other.ca).unwrap(),
    )
    .unwrap();
    let e = impostor.identity().unwrap_err().to_string();
    assert!(e.contains("TLS"), "{e}");
    let mut wrong_name = ImapSource::with_tls(
        tls_config(fake.port, PASS),
        ImapTls::from_ca_pem(&certs.ca)
            .unwrap()
            .with_server_name("imap.example.com"),
    )
    .unwrap();
    let e = wrong_name.identity().unwrap_err().to_string();
    assert!(e.contains("TLS"), "{e}");
    assert!(
        fake.with(|m| m.log.is_empty()),
        "no command, and so no password, crossed a connection that failed verification"
    );
}

#[test]
fn a_tls_client_never_falls_back_to_plain_text() {
    let certs = make_certs();
    let plain = Fake::start(7, msgs(&[1]));
    let mut s = ImapSource::with_tls(
        tls_config(plain.port, PASS),
        ImapTls::from_ca_pem(&certs.ca).unwrap(),
    )
    .unwrap();
    assert!(s.identity().is_err());
    assert!(
        !plain.with(|m| m.log.iter().any(|c| c.starts_with("LOGIN"))),
        "no password went to a server without TLS"
    );
}

#[test]
fn tls_reaches_a_remote_host_and_a_plain_connection_does_not() {
    let certs = make_certs();
    let remote = || ImapConfig {
        host: "mail.example.com".into(),
        ..tls_config(993, PASS)
    };
    assert!(ImapSource::with_tls(remote(), ImapTls::from_ca_pem(&certs.ca).unwrap()).is_ok());
    let e = ImapSource::new(remote()).err().unwrap();
    assert!(e.contains("TLS"), "{e}");
}

struct Certs {
    _dir: TempDir,
    leaf: Vec<u8>,
    key: Vec<u8>,
    ca: Vec<u8>,
}

fn openssl(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("openssl runs");
    assert!(
        out.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A real authority that signs a leaf for 127.0.0.1 and localhost, so rustls accepts it as a trust anchor. A
/// self-signed leaf made by `openssl req -x509` is also marked as a CA, and rustls rightly refuses it.
fn make_certs() -> Certs {
    let dir = TempDir::new();
    let p = dir.0.as_path();
    openssl(
        p,
        &[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
            "-days",
            "2",
            "-subj",
            "/CN=melt-imap-test-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign",
        ],
    );
    openssl(
        p,
        &[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "leaf.key",
            "-out",
            "leaf.csr",
            "-subj",
            "/CN=localhost",
        ],
    );
    std::fs::write(
        p.join("ext.cnf"),
        "subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n",
    )
    .unwrap();
    openssl(
        p,
        &[
            "x509",
            "-req",
            "-in",
            "leaf.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "leaf.pem",
            "-days",
            "2",
            "-extfile",
            "ext.cnf",
        ],
    );
    let read = |n: &str| std::fs::read(p.join(n)).unwrap();
    Certs {
        leaf: read("leaf.pem"),
        key: read("leaf.key"),
        ca: read("ca.pem"),
        _dir: dir,
    }
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let p = std::env::temp_dir().join(format!("melt-imap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
