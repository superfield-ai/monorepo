//! Ephemeral IMAP and SMTP server for tests (blueprint ENV-X-009: tests never touch a shared server).
//!
//! Each `TestMail` is a fresh Greenmail from the pinned image, listening on 127.0.0.1 only, removed on drop. As for
//! Postgres (`testpg`), root starts a container with melt-runtime's own launcher with both ports published, and any
//! other user runs the image's JVM as a plain process (`plain`). As with Postgres there is no fallback: a launcher that cannot run is a loud
//! failure.

use crate::health::{HealthCheck, Probe};
use crate::launch::{Container, Network, Published};
use crate::plain;
use crate::service::ServiceSpec;
use crate::testrt;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// Pinned by digest, so a moved tag cannot change what the tests run. The tag is for people.
pub const IMAGE: &str = "registry-1.docker.io/greenmail/standalone:2.1.3@sha256:d6db42a4fc258fec0948b1ae7b579fd06947cc92087c162ec0597972a6c36850";
/// The address mail is delivered to. The IMAP login is `LOGIN`.
pub const ADDRESS: &str = "test@localhost.com";
pub const LOGIN: &str = "test";
pub const PASSWORD: &str = "test123";
const READY_LIMIT: Duration = Duration::from_secs(120);
const IMAP_PORT: u16 = 3143;
const SMTP_PORT: u16 = 3025;

enum Backend {
    Container {
        // Field order is drop order: stop publishing before the container goes.
        _imap: Option<Published>,
        _smtp: Option<Published>,
        container: Container,
    },
    Plain(plain::Proc),
}

pub struct TestMail {
    backend: Backend,
    pub host: &'static str,
    pub imap_port: u16,
    pub smtp_port: u16,
    pub user: &'static str,
    pub password: &'static str,
}

impl TestMail {
    /// The needs of the real Greenmail image, for the native backend check: its file tree, two loopback ports and
    /// a tcp readiness probe. It starts as the image's own user.
    pub fn profile() -> crate::testrt::HelperProfile {
        crate::testrt::HelperProfile {
            helper: "testmail",
            image: IMAGE.to_string(),
            startup_user: None,
            needs_image_tree: true,
            needs_data_volume: false,
            loopback_ports: &[IMAP_PORT, SMTP_PORT],
            readiness: "tcp",
        }
    }

    /// Start on an explicitly selected backend. Legacy is [`TestMail::start`]. A native request is refused by field
    /// and never falls back to the legacy launcher.
    pub fn start_on(backend: crate::testrt::HelperBackend) -> Result<TestMail, String> {
        crate::testrt::decide(backend, &Self::profile(), &crate::testrt::NATIVE_OBSERVED)?;
        Self::start()
    }

    /// [`TestMail::start_on`] with the backend named by `MELT_TEST_BACKEND`. Unset is the legacy launcher.
    pub fn start_selected() -> Result<TestMail, String> {
        Self::start_on(crate::testrt::HelperBackend::from_env()?)
    }

    pub fn start() -> Result<TestMail, String> {
        if plain::applies() {
            return Self::start_plain();
        }
        let shared = testrt::shared()?;
        let image = testrt::image(IMAGE)?;
        let mut spec = ServiceSpec::new(
            "testmail",
            image,
            HealthCheck {
                probe: Probe::Tcp { port: IMAP_PORT },
                timeout: Duration::from_secs(2),
                interval: Duration::from_millis(200),
                deadline: READY_LIMIT,
            },
        );
        // Rootless runs on the host network, where the test ports are the container's own: bind loopback only, and
        // run one TestMail per host at a time.
        let rootless = testrt::rootless();
        let hostname = if rootless { "127.0.0.1" } else { "0.0.0.0" };
        if rootless {
            spec.network = Network::Host;
        }
        spec.env = vec![(
            "GREENMAIL_OPTS".into(),
            format!(
                "-Dgreenmail.setup.test.all -Dgreenmail.hostname={hostname} -Dgreenmail.users={LOGIN}:{PASSWORD}@localhost.com"
            ),
        )];
        spec.read_only_root = false;
        spec.stop_grace = Duration::from_millis(100);
        let container = shared.rt.run(&spec).map_err(|e| e.to_string())?;
        let (imap, smtp, imap_port, smtp_port) = if rootless {
            (None, None, IMAP_PORT, SMTP_PORT)
        } else {
            let imap = container
                .publish_loopback(IMAP_PORT)
                .map_err(|e| e.to_string())?;
            let smtp = container
                .publish_loopback(SMTP_PORT)
                .map_err(|e| e.to_string())?;
            let (i, s) = (imap.port(), smtp.port());
            (Some(imap), Some(smtp), i, s)
        };
        let mut mail = TestMail {
            imap_port,
            smtp_port,
            backend: Backend::Container {
                _imap: imap,
                _smtp: smtp,
                container,
            },
            host: "127.0.0.1",
            user: LOGIN,
            password: PASSWORD,
        };
        mail.wait_ready()?;
        Ok(mail)
    }

    /// Run Greenmail's JVM as a plain process of this user, from the image's unpacked layers and under its own
    /// loader, on two random loopback ports.
    fn start_plain() -> Result<TestMail, String> {
        let img = plain::image(IMAGE, |_| Ok(()))?;
        let mut last = String::new();
        for _ in 0..5 {
            let dir = plain::RunDir::new()?;
            let (smtp_port, imap_port, api_port) = (
                plain::free_port()?,
                plain::free_port()?,
                plain::free_port()?,
            );
            let java = "/usr/lib/jvm/zulu11/bin/java";
            let mut cmd = img.command(java)?;
            let home = plain::resolve_in(&img.root, "/home/greenmail")
                .ok_or("the image has no /home/greenmail")?;
            cmd.arg("-Djava.net.preferIPv4Stack=true");
            for (proto, port) in [("smtp", smtp_port), ("imap", imap_port), ("api", api_port)] {
                cmd.arg(format!("-Dgreenmail.{proto}.hostname=127.0.0.1"));
                cmd.arg(format!("-Dgreenmail.{proto}.port={port}"));
            }
            cmd.arg(format!(
                "-Dgreenmail.users={LOGIN}:{PASSWORD}@localhost.com"
            ));
            cmd.arg("-jar").arg(home.join("greenmail-standalone.jar"));
            cmd.env(
                "JAVA_HOME",
                plain::resolve_in(&img.root, "/usr/lib/jvm/zulu11")
                    .ok_or("the image has no JVM")?,
            )
            .env("LANG", "C.UTF-8");
            cmd.current_dir(&home);
            let proc = plain::spawn(dir, cmd)?;
            let mut mail = TestMail {
                backend: Backend::Plain(proc),
                host: "127.0.0.1",
                imap_port,
                smtp_port,
                user: LOGIN,
                password: PASSWORD,
            };
            match mail.wait_ready() {
                Ok(()) => return Ok(mail),
                Err(e) if e.contains("Address already in use") => last = e,
                Err(e) => return Err(e),
            }
        }
        Err(last)
    }

    fn wait_ready(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + READY_LIMIT;
        while !self.imap_ready() {
            let exited = match &mut self.backend {
                Backend::Container { container, .. } => container
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|e| format!("{e:?}")),
                Backend::Plain(p) => p.try_wait().map(|e| e.to_string()),
            };
            if let Some(exit) = exited {
                return Err(format!(
                    "the service exited ({exit}). Log tail:\n{}",
                    self.log_tail()
                ));
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "IMAP never became ready. Log tail:\n{}",
                    self.log_tail()
                ));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok(())
    }

    fn log_tail(&self) -> String {
        match &self.backend {
            Backend::Container { container, .. } => container.log_tail(4000),
            Backend::Plain(p) => p.log_tail(4000),
        }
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
        if let Backend::Container { container, .. } = &self.backend {
            let _ = container.stop(Duration::from_millis(100));
        }
        // A plain server stops when its `Proc` drops.
    }
}

/// Start a `TestMail`, or fail the test loudly.
pub fn start() -> TestMail {
    match TestMail::start() {
        Ok(m) => m,
        Err(e) => panic!(
            "\n\nMail tests require the melt launcher and it is not usable.\n  cause: {e}\n  fix: run as an ordinary user whose session has a delegated cgroup (set MELT_TEST_ALLOW_NO_CGROUP=1 to run without limits), or as root on a Linux host with cgroup v2, and make sure the image registry is reachable the first time. Rootless containers need the host prerequisites in docs/design/runtime.md, Host requirements.\n  These tests cannot be skipped.\n"
        ),
    }
}
