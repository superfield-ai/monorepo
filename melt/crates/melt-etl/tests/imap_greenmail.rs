//! The IMAP adapter against a real mail server (Greenmail in a container), then through the runner into Postgres.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::init::{default_roles, run, InitPlan};
use melt_etl::imap::{ImapConfig, ImapSource};
use melt_etl::reconcile::read_payload;
use melt_etl::store::apply;
use melt_etl::{Config, Cursor, Fetched, NoHooks, Runner, Source, Status};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testmail::{self, TestMail};
use melt_runtime::testpg::{self, TestPg, DATABASE, USER};
use std::sync::Arc;
use std::time::Duration;

fn source(mail: &TestMail) -> ImapSource {
    ImapSource::new(ImapConfig {
        account: "greenmail".into(),
        host: mail.host.into(),
        port: mail.imap_port,
        user: mail.user.into(),
        password: Redacted::new(mail.password.into()),
        mailbox: "INBOX".into(),
        timeout: Duration::from_secs(20),
        max_message_bytes: 1 << 20,
    })
    .unwrap()
}

fn bodies(items: &[Fetched]) -> Vec<String> {
    items
        .iter()
        .map(|f| match f {
            Fetched::Ok(i) => String::from_utf8_lossy(&i.payload).into_owned(),
            other => panic!("expected an item, got {other:?}"),
        })
        .collect()
}

fn wait_for_count(s: &mut ImapSource, after: Cursor, want: usize) -> Vec<Fetched> {
    // SMTP delivery to the mailbox is asynchronous. Poll, with a deadline.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let got = s.fetch_after(after, 100).unwrap();
        if got.len() >= want || std::time::Instant::now() > deadline {
            return got;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
fn a_real_server_gives_messages_in_uid_order_and_new_mail_appears_after_the_cursor() {
    let mail = testmail::start();
    mail.send("one", "first body").unwrap();
    // Two messages with the same Message-ID, and one whose MIME is broken.
    mail.deliver_raw(
        "From: a@x\r\nTo: b@x\r\nSubject: dup1\r\nMessage-ID: <same@x>\r\n\r\ndup one",
    )
    .unwrap();
    mail.deliver_raw(
        "From: a@x\r\nTo: b@x\r\nSubject: dup2\r\nMessage-ID: <same@x>\r\n\r\ndup two",
    )
    .unwrap();
    mail.deliver_raw("Subject: broken\r\nContent-Type: multipart/mixed; boundary=\r\n\r\n--\r\n=?utf-8?B?!!!\r\n.leading dot line\r\n").unwrap();

    let mut s = source(&mail);
    let epoch = s.identity().unwrap();
    assert!(epoch.parse::<u64>().unwrap() > 0, "{epoch}");
    let got = wait_for_count(&mut s, Cursor::START, 4);
    assert_eq!(got.len(), 4);
    let uids: Vec<i64> = got.iter().map(|f| f.cursor().position).collect();
    assert!(uids.windows(2).all(|w| w[0] < w[1]), "ascending: {uids:?}");
    assert_eq!(got[0].id(), format!("{epoch}:{}", uids[0]));
    let text = bodies(&got);
    assert!(text[0].contains("Subject: one") && text[0].contains("first body"));
    assert!(
        text[1].contains("dup one") && text[2].contains("dup two"),
        "same Message-ID, two items"
    );
    assert!(
        text[3].contains("!!!") && text[3].contains(".leading dot line"),
        "the broken message landed raw: {:?}",
        text[3]
    );

    // Nothing after the last cursor, until new mail arrives.
    let last = *got.last().map(|f| f.cursor()).iter().next().unwrap();
    assert!(s.fetch_after(last, 10).unwrap().is_empty());
    mail.send("five", "arrived later").unwrap();
    let fresh = wait_for_count(&mut s, last, 1);
    assert_eq!(fresh.len(), 1);
    assert!(bodies(&fresh)[0].contains("arrived later"));
    assert!(fresh[0].cursor() > last);

    // Enumeration agrees with fetching, and only UID commands were sent.
    let ids = s.enumerate_after(Cursor::START, 100).unwrap();
    assert_eq!(ids.len(), 5);
    for c in s.command_log() {
        assert!(!c.starts_with("SELECT") && !c.contains("STORE"), "{c}");
        assert!(
            !c.starts_with("FETCH") && !c.starts_with("SEARCH"),
            "sequence-number command {c}"
        );
    }
    // A wrong password is a clean failure.
    let mut bad = ImapSource::new(ImapConfig {
        account: "greenmail".into(),
        host: mail.host.into(),
        port: mail.imap_port,
        user: mail.user.into(),
        password: Redacted::new("nope".into()),
        mailbox: "INBOX".into(),
        timeout: Duration::from_secs(20),
        max_message_bytes: 1 << 20,
    })
    .unwrap();
    assert!(bad.identity().is_err());
}

fn opts(pg: &TestPg, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

#[test]
fn the_runner_lands_a_mailbox_encrypted_advances_by_uid_and_resumes_with_new_mail() {
    let mail = testmail::start();
    let pg = testpg::start();
    let roles = default_roles()
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    run(&InitPlan {
        admin: opts(&pg, USER, &pg.password, DATABASE),
        roles,
    })
    .unwrap();
    apply(&mut Connection::connect(&opts(&pg, USER, &pg.password, "superfield_app")).unwrap())
        .unwrap();
    let kms = Arc::new(Kms::new(vec![(1, [9u8; 32])]).unwrap());
    let mut app = Connection::connect(&opts(&pg, "app_rw", "pw", "superfield_app")).unwrap();
    let admin = || Connection::connect(&opts(&pg, USER, &pg.password, "superfield_app")).unwrap();
    let scalar = |sql: &str| admin().query(sql, &[]).unwrap().rows[0][0].clone().unwrap();

    for n in 1..=3 {
        mail.send(&format!("m{n}"), &format!("body number {n}"))
            .unwrap();
    }
    let mut s = source(&mail);
    // Wait until all three are visible, so one run sees them.
    wait_for_count(&mut s, Cursor::START, 3);
    let cfg = Config {
        batch: 2,
        ..Config::new("imap-raw")
    };
    let r = Runner::new(&mut app, kms.clone(), cfg)
        .run(&mut s, &mut NoHooks)
        .unwrap();
    assert_eq!(
        (r.fetched, r.persisted, r.batches, r.status),
        (3, 3, 2, Status::Completed)
    );
    assert_eq!(scalar("select count(*)::text from etl_raw"), "3");
    let key = s.key();
    let committed: i64 = scalar(&format!(
        "select committed_pos::text from etl_journal where source_key = '{key}'"
    ))
    .parse()
    .unwrap();
    assert_eq!(
        committed, r.ended_at.position,
        "the cursor is the last UID landed"
    );

    // At rest the raw message is ciphertext, and it opens to the exact bytes.
    let dump = scalar("select string_agg(payload, '|') from etl_raw");
    assert!(!dump.contains("body number"), "plaintext at rest: {dump}");
    let opened = read_payload(
        &mut app,
        kms.as_ref(),
        "imap-raw",
        &key,
        &r.epoch,
        &format!("{}:{}", r.epoch, committed),
    )
    .unwrap()
    .expect("the message is in the sink");
    assert!(String::from_utf8_lossy(&opened).contains("body number 3"));

    // A second run finds nothing. New mail lands on the next run, and only the new mail.
    let again = Runner::new(&mut app, kms.clone(), Config::new("imap-raw"))
        .run(&mut s, &mut NoHooks)
        .unwrap();
    assert_eq!((again.fetched, again.persisted), (0, 0));
    mail.send("m4", "body number 4").unwrap();
    wait_for_count(&mut s, r.ended_at, 1);
    let more = Runner::new(&mut app, kms, Config::new("imap-raw"))
        .run(&mut s, &mut NoHooks)
        .unwrap();
    assert_eq!((more.fetched, more.persisted), (1, 1));
    assert_eq!(scalar("select count(*)::text from etl_raw"), "4");
}
