//! The health contract: one probe per service, run by the launcher inside the container's network namespace.
//! The probe kinds and health states are defined here. The `deployment` module behind the `redesign-pending`
//! feature has its own `HealthProbe` and `HealthStatus` of the same shape; nothing here imports it.
//!
//! Moved from `melt-runtime` by feature `fastenv-launcher-from-melt`, with its tests. What moved is the contract
//! (the probe kinds, the timing, the states) and the dispatch of one attempt ([`probe_once`]). How a probe reaches
//! the container's network namespace is the launcher's: melt-runtime's legacy `Container` implements
//! [`ProbeTarget`] with its own `setns` thread, HTTP client and Postgres client, unchanged. Melt keeps health
//! policy (when a new container is refused, rollback) as `docs/technical/runtime-architecture/` assigns it.

use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    /// `GET http://127.0.0.1:<port><path>` inside the container. A 2xx status is healthy.
    Http { port: u16, path: String },
    /// A TCP connect to `127.0.0.1:<port>` inside the container.
    Tcp { port: u16 },
    /// A real Postgres login to `127.0.0.1:<port>` inside the container. The server must verify the supplied
    /// credential; a server that still starts up answers `57P03` and is not healthy.
    Postgres {
        port: u16,
        user: String,
        database: String,
        password: String,
        password_file: String,
    },
    /// A real Postgres login as `user` to `database` through the role's CCSD Postgres broker, which listens at
    /// `<endpoint>/.s.PGSQL.<socket>` on the host and holds the password itself (ccsd ADR 0013). The probe holds no
    /// password and reads no file. The broker logs in to the server upstream, so a server that still starts up is
    /// refused there and the probe is not healthy (feature `melt-postgres-admin-password-via-ccsd`).
    PostgresBroker {
        endpoint: std::path::PathBuf,
        socket: u16,
        user: String,
        database: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthCheck {
    pub probe: Probe,
    /// The limit on one probe attempt.
    pub timeout: Duration,
    /// The pause between attempts while a new container starts.
    pub interval: Duration,
    /// How long a new container has to become healthy before it is stopped and refused.
    pub deadline: Duration,
}

impl HealthCheck {
    /// An HTTP probe with a 2 second timeout, a 100 ms interval, and a 30 second deadline.
    pub fn http(port: u16, path: &str) -> HealthCheck {
        HealthCheck {
            probe: Probe::Http {
                port,
                path: path.to_string(),
            },
            timeout: Duration::from_secs(2),
            interval: Duration::from_millis(100),
            deadline: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// The probe passed.
    Healthy,
    /// A new container whose probe has not passed yet.
    Starting,
    /// The probe failed.
    Unhealthy,
    /// PID 1 has exited, or no container runs.
    Stopped,
}

/// What a probe needs from a running container: three connections made inside its network namespace.
pub trait ProbeTarget {
    type Error: ToString;
    /// `GET http://127.0.0.1:<port><path>`. Returns the status and a bounded body.
    fn http_get(
        &self,
        port: u16,
        path: &str,
        timeout: Duration,
    ) -> Result<(u16, String), Self::Error>;
    /// A TCP connect to `127.0.0.1:<port>`.
    fn tcp_connect(&self, port: u16, timeout: Duration) -> Result<(), Self::Error>;
    /// A real Postgres login to `127.0.0.1:<port>`, verified with the supplied credential.
    fn postgres_ready(
        &self,
        port: u16,
        user: &str,
        database: &str,
        password: &str,
        timeout: Duration,
    ) -> Result<(), Self::Error>;
    /// A real Postgres login through the CCSD broker at `<endpoint>/.s.PGSQL.<socket>`, with no password: the
    /// broker authenticates upstream. The socket is on the host, so this is not made inside the container.
    fn postgres_broker_ready(
        &self,
        endpoint: &std::path::Path,
        socket: u16,
        user: &str,
        database: &str,
        timeout: Duration,
    ) -> Result<(), Self::Error>;
}

/// One probe attempt. `Err` carries the reason it failed.
pub fn probe_once<T: ProbeTarget>(c: &T, check: &HealthCheck) -> Result<(), String> {
    match &check.probe {
        Probe::Http { port, path } => match c.http_get(*port, path, check.timeout) {
            Ok((status, _)) if (200..300).contains(&status) => Ok(()),
            Ok((status, _)) => Err(format!("GET {path} answered {status}")),
            Err(e) => Err(e.to_string()),
        },
        Probe::Tcp { port } => c
            .tcp_connect(*port, check.timeout)
            .map_err(|e| e.to_string()),
        Probe::Postgres {
            port,
            user,
            database,
            password,
            ..
        } => c
            .postgres_ready(*port, user, database, password, check.timeout)
            .map_err(|e| e.to_string()),
        Probe::PostgresBroker {
            endpoint,
            socket,
            user,
            database,
        } => c
            .postgres_broker_ready(endpoint, *socket, user, database, check.timeout)
            .map_err(|e| e.to_string()),
    }
}

/// The Postgres startup handshake over an open stream. Sends a protocol 3.0 startup message for `postgres` and reads
/// the first reply. An authentication request (`R`) means the server accepts logins. An error response (`E`) is
/// unhealthy and carries its SQLSTATE, for example `57P03` while the server starts up.
#[cfg(test)]
pub fn postgres_handshake<S: std::io::Read + std::io::Write>(mut s: S) -> Result<(), String> {
    let mut body = Vec::new();
    body.extend_from_slice(&196608u32.to_be_bytes());
    for part in ["user", "postgres", "database", "postgres"] {
        body.extend_from_slice(part.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut msg = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    msg.extend_from_slice(&body);
    s.write_all(&msg).map_err(|e| e.to_string())?;
    let mut head = [0u8; 5];
    s.read_exact(&mut head).map_err(|e| e.to_string())?;
    match head[0] {
        b'R' => Ok(()),
        b'E' => {
            let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
            let mut rest = vec![0u8; len.saturating_sub(4).min(4096)];
            s.read_exact(&mut rest).map_err(|e| e.to_string())?;
            let state = rest
                .split(|b| *b == 0)
                .find_map(|f| f.strip_prefix(b"C"))
                .map(|c| String::from_utf8_lossy(c).into_owned())
                .unwrap_or_default();
            Err(format!("error response {state}"))
        }
        other => Err(format!("unexpected reply byte {other:#04x}")),
    }
}

#[cfg(test)]
mod tests {
    use super::postgres_handshake;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    /// A server that reads the startup message and sends `reply`.
    fn serve(reply: Vec<u8>) -> TcpStream {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut len = [0u8; 4];
            c.read_exact(&mut len).unwrap();
            let mut rest = vec![0u8; u32::from_be_bytes(len) as usize - 4];
            c.read_exact(&mut rest).unwrap();
            assert_eq!(&rest[..4], &196608u32.to_be_bytes());
            c.write_all(&reply).unwrap();
        });
        TcpStream::connect(addr).unwrap()
    }

    fn error_response(code: &str) -> Vec<u8> {
        let mut fields = Vec::new();
        for (tag, v) in [(b'S', "FATAL"), (b'C', code), (b'M', "x")] {
            fields.push(tag);
            fields.extend_from_slice(v.as_bytes());
            fields.push(0);
        }
        fields.push(0);
        let mut out = vec![b'E'];
        out.extend_from_slice(&((fields.len() + 4) as u32).to_be_bytes());
        out.extend_from_slice(&fields);
        out
    }

    #[test]
    fn an_authentication_request_is_healthy() {
        let mut ok = vec![b'R', 0, 0, 0, 8];
        ok.extend_from_slice(&10u32.to_be_bytes());
        assert_eq!(postgres_handshake(serve(ok)), Ok(()));
    }

    #[test]
    fn a_server_that_is_starting_up_is_not_healthy() {
        let err = postgres_handshake(serve(error_response("57P03"))).unwrap_err();
        assert!(err.contains("57P03"), "{err}");
    }

    #[test]
    fn a_closed_connection_is_not_healthy() {
        assert!(postgres_handshake(serve(Vec::new())).is_err());
    }

    /// A target that answers each probe kind from a script, to test the dispatch alone.
    struct Scripted {
        status: u16,
        tcp_ok: bool,
        pg_ok: bool,
    }

    impl super::ProbeTarget for Scripted {
        type Error = String;
        fn http_get(
            &self,
            _: u16,
            _: &str,
            _: std::time::Duration,
        ) -> Result<(u16, String), String> {
            Ok((self.status, String::new()))
        }
        fn tcp_connect(&self, port: u16, _: std::time::Duration) -> Result<(), String> {
            if self.tcp_ok {
                Ok(())
            } else {
                Err(format!("connect {port}: refused"))
            }
        }
        fn postgres_ready(
            &self,
            _: u16,
            _: &str,
            _: &str,
            _: &str,
            _: std::time::Duration,
        ) -> Result<(), String> {
            if self.pg_ok {
                Ok(())
            } else {
                Err("57P03".into())
            }
        }
        fn postgres_broker_ready(
            &self,
            endpoint: &std::path::Path,
            socket: u16,
            _: &str,
            _: &str,
            _: std::time::Duration,
        ) -> Result<(), String> {
            if self.pg_ok {
                Ok(())
            } else {
                Err(format!(
                    "broker {}/.s.PGSQL.{socket}: 57P03",
                    endpoint.display()
                ))
            }
        }
    }

    #[test]
    fn one_attempt_is_healthy_only_on_a_2xx_a_connect_or_a_login() {
        use super::{probe_once, HealthCheck, Probe};
        let t = |status, tcp_ok, pg_ok| Scripted {
            status,
            tcp_ok,
            pg_ok,
        };
        let http = HealthCheck::http(8080, "/healthz");
        assert_eq!(probe_once(&t(204, false, false), &http), Ok(()));
        let err = probe_once(&t(503, true, true), &http).unwrap_err();
        assert!(err.contains("503"), "{err}");
        let tcp = HealthCheck {
            probe: Probe::Tcp { port: 5432 },
            ..http.clone()
        };
        assert_eq!(probe_once(&t(500, true, false), &tcp), Ok(()));
        assert!(probe_once(&t(200, false, true), &tcp).is_err());
        let pg = HealthCheck {
            probe: Probe::Postgres {
                port: 5432,
                user: "u".into(),
                database: "d".into(),
                password: "p".into(),
                password_file: "pg-password".into(),
            },
            ..http
        };
        assert_eq!(probe_once(&t(500, false, true), &pg), Ok(()));
        assert_eq!(probe_once(&t(200, true, false), &pg).unwrap_err(), "57P03");
        // Through the admin role's CCSD broker: no password in the probe, and the broker's answer decides.
        let broker = HealthCheck {
            probe: Probe::PostgresBroker {
                endpoint: "/srv/pg-admin".into(),
                socket: 6551,
                user: "postgres".into(),
                database: "postgres".into(),
            },
            ..pg
        };
        assert_eq!(probe_once(&t(500, false, true), &broker), Ok(()));
        assert_eq!(
            probe_once(&t(200, true, false), &broker).unwrap_err(),
            "broker /srv/pg-admin/.s.PGSQL.6551: 57P03"
        );
    }
}
