//! The health contract: one probe per service, run by the launcher inside the container's network namespace.
//! The probe kinds and health states mirror fastenv's `deployment::HealthProbe` and `HealthStatus`
//! (`crates/fastenv/src/deployment.rs`), read, not linked. See `docs/design/runtime.md`.

use std::time::Duration;

use crate::launch::Container;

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

/// One probe attempt. `Err` carries the reason it failed.
pub(crate) fn probe_once(c: &Container, check: &HealthCheck) -> Result<(), String> {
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
    }
}

/// The Postgres startup handshake over an open stream. Sends a protocol 3.0 startup message for `postgres` and reads
/// the first reply. An authentication request (`R`) means the server accepts logins. An error response (`E`) is
/// unhealthy and carries its SQLSTATE, for example `57P03` while the server starts up.
#[cfg(test)]
pub(crate) fn postgres_handshake<S: std::io::Read + std::io::Write>(
    mut s: S,
) -> Result<(), String> {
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
}
