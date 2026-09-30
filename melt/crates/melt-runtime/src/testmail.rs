//! Ephemeral IMAP and SMTP server for tests (blueprint ENV-X-009: tests never touch a shared server).
//!
//! Each `TestMail` is a fresh Greenmail container with both ports published on 127.0.0.1 only, removed on drop, and
//! labelled like `testpg` containers so `testpg::sweep_orphans` cleans up after a crashed run. As with Postgres there
//! is no fallback: a missing Docker is a loud failure.

use crate::testpg::{docker, LABEL};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

pub const IMAGE: &str = "greenmail/standalone:2.1.3";
/// The address mail is delivered to. The IMAP login is `LOGIN`.
pub const ADDRESS: &str = "test@localhost.com";
pub const LOGIN: &str = "test";
pub const PASSWORD: &str = "test123";
const READY_LIMIT: Duration = Duration::from_secs(120);

pub struct TestMail {
    id: String,
    pub host: &'static str,
    pub imap_port: u16,
    pub smtp_port: u16,
    pub user: &'static str,
    pub password: &'static str,
}

fn published(id: &str, container_port: &str) -> Result<u16, String> {
    let out = docker(&["port", id, container_port])?;
    crate::testpg::parse_port(&out).ok_or_else(|| format!("bad port output {out:?}"))
}

impl TestMail {
    pub fn start() -> Result<TestMail, String> {
        let opts = format!(
            "GREENMAIL_OPTS=-Dgreenmail.setup.test.all -Dgreenmail.hostname=0.0.0.0 -Dgreenmail.users={LOGIN}:{PASSWORD}@localhost.com"
        );
        let id = docker(&[
            "run",
            "-d",
            "--rm",
            "--label",
            LABEL,
            "-p",
            "127.0.0.1::3143",
            "-p",
            "127.0.0.1::3025",
            "-e",
            &opts,
            IMAGE,
        ])?;
        let mut mail = TestMail {
            id,
            host: "127.0.0.1",
            imap_port: 0,
            smtp_port: 0,
            user: LOGIN,
            password: PASSWORD,
        };
        let deadline = Instant::now() + READY_LIMIT;
        loop {
            match (
                published(&mail.id, "3143/tcp"),
                published(&mail.id, "3025/tcp"),
            ) {
                (Ok(i), Ok(s)) => {
                    mail.imap_port = i;
                    mail.smtp_port = s;
                    break;
                }
                _ if Instant::now() > deadline => return Err("ports were never published".into()),
                _ => std::thread::sleep(Duration::from_millis(300)),
            }
        }
        while !mail.imap_ready() {
            if Instant::now() > deadline {
                return Err("IMAP never became ready".into());
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok(mail)
    }

    /// Ready means a real login works, not only that the port answers. The account is created a moment after the
    /// listener starts.
    fn imap_ready(&self) -> bool {
        let Ok(mut addrs) = (self.host, self.imap_port).to_socket_addrs() else {
            return false;
        };
        let Some(addr) = addrs.next() else {
            return false;
        };
        let Ok(stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let Ok(mut out) = stream.try_clone() else {
            return false;
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || !line.contains("OK") {
            return false;
        }
        let login = format!("r1 LOGIN \"{LOGIN}\" \"{PASSWORD}\"\r\n");
        if out.write_all(login.as_bytes()).is_err() {
            return false;
        }
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return false;
            }
            if line.starts_with("r1 ") {
                return line.starts_with("r1 OK");
            }
        }
    }

    /// Deliver one message to the test mailbox over SMTP. `raw` is the whole RFC 5322 message with CRLF line ends.
    pub fn deliver_raw(&self, raw: &str) -> Result<(), String> {
        let stream = TcpStream::connect((self.host, self.smtp_port)).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        let mut out = stream;
        let expect = |reader: &mut BufReader<TcpStream>, code: &str| -> Result<(), String> {
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).map_err(|e| e.to_string())?;
                if !line.starts_with(code) {
                    return Err(format!("SMTP said {line:?}, wanted {code}"));
                }
                if line.as_bytes().get(3) != Some(&b'-') {
                    return Ok(());
                }
            }
        };
        expect(&mut reader, "220")?;
        let say = |out: &mut TcpStream, text: &str| {
            out.write_all(text.as_bytes()).map_err(|e| e.to_string())
        };
        say(&mut out, "EHLO test\r\n")?;
        expect(&mut reader, "250")?;
        say(&mut out, &format!("MAIL FROM:<{ADDRESS}>\r\n"))?;
        expect(&mut reader, "250")?;
        say(&mut out, &format!("RCPT TO:<{ADDRESS}>\r\n"))?;
        expect(&mut reader, "250")?;
        say(&mut out, "DATA\r\n")?;
        expect(&mut reader, "354")?;
        // Dot-stuff any line that starts with a dot, then end with a lone dot.
        let stuffed: String = raw
            .split("\r\n")
            .map(|l| {
                if l.starts_with('.') {
                    format!(".{l}")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        say(&mut out, &format!("{stuffed}\r\n.\r\n"))?;
        expect(&mut reader, "250")?;
        say(&mut out, "QUIT\r\n")?;
        Ok(())
    }

    /// A simple text message with a subject.
    pub fn send(&self, subject: &str, body: &str) -> Result<(), String> {
        self.deliver_raw(&format!(
            "From: {ADDRESS}\r\nTo: {ADDRESS}\r\nSubject: {subject}\r\nMessage-ID: <{subject}@test>\r\n\r\n{body}"
        ))
    }
}

impl Drop for TestMail {
    fn drop(&mut self) {
        let _ = docker(&["rm", "-f", &self.id]);
    }
}

/// Start a `TestMail`, or fail the test loudly.
pub fn start() -> TestMail {
    match TestMail::start() {
        Ok(m) => m,
        Err(e) => panic!(
            "\n\nMail tests require Docker and it is not usable.\n  cause: {e}\n  fix: install Docker, start the daemon, and make sure this user can run `docker ps`.\n  These tests cannot be skipped.\n"
        ),
    }
}
