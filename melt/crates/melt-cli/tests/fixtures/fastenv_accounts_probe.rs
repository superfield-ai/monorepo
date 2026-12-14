//! The probe workload of `tests/native_separate_accounts_hand_run.rs`: one static binary, std only, built with rustc
//! by `tests/native_separate_accounts_hand_run.sh build`. Its image is `melt image build --binary` of it, so it runs
//! as `/app/probe`.
//!
//! - `probe sleep` answers TCP on port 9100, the service's `tcp` health check, and runs until stopped.
//! - `probe pg` logs in to Postgres as libpq does with `host=$MELT_DB_HOST port=$MELT_DB_PORT` and no password: the
//!   Unix socket `$MELT_DB_HOST/.s.PGSQL.$MELT_DB_PORT`, a protocol 3.0 startup naming `$MELT_DB_USER` and
//!   `$MELT_DB_NAME`, then `select current_user`. It exits 0 only when the server says it is `$MELT_DB_USER`.
//! - `probe connect <host:port>` finds the job's loopback listen port for `host:port` in `MELT_OUTSIDE_EGRESS`
//!   (`host:port=listen_port`, comma-separated, as melt-http reads it), connects there, which is the job's relay
//!   agent, sends a TLS 1.2 ClientHello with `host` as its server name, and exits 0 only when the answer is a TLS
//!   handshake record holding a ServerHello. So a byte went through the relay to a TLS server and back.
//!
//! Every outcome is one line on standard error, and the exit code says which: 0 success, 2 usage, 3 failure.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn fail(why: String) -> ! {
    eprintln!("probe: {why}");
    std::process::exit(3)
}

fn sleep() -> ! {
    let l = TcpListener::bind("0.0.0.0:9100").unwrap_or_else(|e| fail(format!("bind 9100: {e}")));
    eprintln!("probe: sleep: listening on 9100");
    for c in l.incoming() {
        drop(c);
    }
    fail("the listener ended".into())
}

fn read_message(s: &mut UnixStream) -> Result<(u8, Vec<u8>), String> {
    let mut head = [0u8; 5];
    s.read_exact(&mut head).map_err(|e| format!("read: {e}"))?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if !(4..=1 << 20).contains(&len) {
        return Err(format!("bad message length {len}"));
    }
    let mut body = vec![0u8; len - 4];
    s.read_exact(&mut body).map_err(|e| format!("read: {e}"))?;
    Ok((head[0], body))
}

fn error_text(body: &[u8]) -> String {
    body.split(|b| *b == 0)
        .filter(|f| f.first() == Some(&b'M') || f.first() == Some(&b'C'))
        .map(|f| String::from_utf8_lossy(&f[1..]).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn pg() -> Result<String, String> {
    let var = |k: &str| std::env::var(k).map_err(|_| format!("{k} is not set"));
    let (host, port, user, db) = (
        var("MELT_DB_HOST")?,
        var("MELT_DB_PORT")?,
        var("MELT_DB_USER")?,
        var("MELT_DB_NAME")?,
    );
    let path = format!("{host}/.s.PGSQL.{port}");
    let mut s = UnixStream::connect(&path).map_err(|e| format!("connect {path}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut body = Vec::new();
    body.extend_from_slice(&196608u32.to_be_bytes());
    for (k, v) in [("user", user.as_str()), ("database", db.as_str())] {
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut startup = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    startup.extend_from_slice(&body);
    s.write_all(&startup).map_err(|e| format!("write: {e}"))?;
    loop {
        match read_message(&mut s)? {
            (b'R', b) if b.len() >= 4 && b[..4] == [0, 0, 0, 0] => {}
            (b'R', _) => return Err("the endpoint asked for a password".into()),
            (b'E', b) => return Err(error_text(&b)),
            (b'Z', _) => break,
            _ => {}
        }
    }
    let sql = b"select current_user\0";
    let mut q = vec![b'Q'];
    q.extend_from_slice(&((sql.len() + 4) as u32).to_be_bytes());
    q.extend_from_slice(sql);
    s.write_all(&q).map_err(|e| format!("write: {e}"))?;
    let mut got = None;
    loop {
        match read_message(&mut s)? {
            (b'D', b) if b.len() >= 6 => {
                let len = i32::from_be_bytes([b[2], b[3], b[4], b[5]]);
                if len >= 0 && b.len() >= 6 + len as usize {
                    got = Some(String::from_utf8_lossy(&b[6..6 + len as usize]).into_owned());
                }
            }
            (b'E', b) => return Err(error_text(&b)),
            (b'Z', _) => break,
            _ => {}
        }
    }
    let _ = s.write_all(&[b'X', 0, 0, 0, 4]);
    let got = got.ok_or("no row")?;
    if got != user {
        return Err(format!("logged in as {got}, not {user}"));
    }
    Ok(got)
}

/// A TLS 1.2 ClientHello naming `host`, as bytes on the wire.
fn client_hello(host: &str) -> Vec<u8> {
    fn u16b(v: usize) -> [u8; 2] {
        (v as u16).to_be_bytes()
    }
    let mut ext = Vec::new();
    // server_name
    let name = host.as_bytes();
    let mut sni = Vec::new();
    sni.extend_from_slice(&u16b(name.len() + 3));
    sni.push(0);
    sni.extend_from_slice(&u16b(name.len()));
    sni.extend_from_slice(name);
    ext.extend_from_slice(&[0, 0]);
    ext.extend_from_slice(&u16b(sni.len()));
    ext.extend_from_slice(&sni);
    // supported_groups: x25519, secp256r1, secp384r1
    ext.extend_from_slice(&[
        0x00, 0x0a, 0x00, 0x08, 0x00, 0x06, 0x00, 0x1d, 0x00, 0x17, 0x00, 0x18,
    ]);
    // ec_point_formats: uncompressed
    ext.extend_from_slice(&[0x00, 0x0b, 0x00, 0x02, 0x01, 0x00]);
    // signature_algorithms: rsa_pss_rsae_sha256, rsa_pkcs1_sha256, ecdsa_secp256r1_sha256, rsa_pss_rsae_sha384
    ext.extend_from_slice(&[
        0x00, 0x0d, 0x00, 0x0a, 0x00, 0x08, 0x08, 0x04, 0x04, 0x01, 0x04, 0x03, 0x08, 0x05,
    ]);
    let mut hello = vec![0x03, 0x03];
    let mut random = [0u8; 32];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut random);
    }
    hello.extend_from_slice(&random);
    hello.push(0); // no session id
                   // ECDHE-RSA-AES128-GCM-SHA256, ECDHE-RSA-AES256-GCM-SHA384, ECDHE-ECDSA-AES128-GCM-SHA256,
                   // ECDHE-ECDSA-AES256-GCM-SHA384, ECDHE-RSA-CHACHA20-POLY1305
    let suites = [0xc0, 0x2f, 0xc0, 0x30, 0xc0, 0x2b, 0xc0, 0x2c, 0xcc, 0xa8];
    hello.extend_from_slice(&u16b(suites.len()));
    hello.extend_from_slice(&suites);
    hello.extend_from_slice(&[1, 0]); // compression: null
    hello.extend_from_slice(&u16b(ext.len()));
    hello.extend_from_slice(&ext);
    let mut hs = vec![1];
    hs.extend_from_slice(&(hello.len() as u32).to_be_bytes()[1..]);
    hs.extend_from_slice(&hello);
    let mut rec = vec![0x16, 0x03, 0x01];
    rec.extend_from_slice(&u16b(hs.len()));
    rec.extend_from_slice(&hs);
    rec
}

fn connect(target: &str) -> Result<String, String> {
    let map = std::env::var("MELT_OUTSIDE_EGRESS")
        .map_err(|_| "MELT_OUTSIDE_EGRESS is not set".to_string())?;
    let port = map
        .split(',')
        .find_map(|e| {
            e.split_once('=')
                .filter(|(k, _)| *k == target)
                .map(|(_, p)| p.to_string())
        })
        .ok_or_else(|| format!("{target} is not in MELT_OUTSIDE_EGRESS {map:?}"))?;
    let host = target.rsplit_once(':').map(|(h, _)| h).unwrap_or(target);
    let addr = format!("127.0.0.1:{port}");
    let mut s = TcpStream::connect(&addr).map_err(|e| format!("connect {addr}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    s.write_all(&client_hello(host))
        .map_err(|e| format!("write: {e}"))?;
    let mut head = [0u8; 6];
    s.read_exact(&mut head)
        .map_err(|e| format!("no TLS answer through {addr}: {e}"))?;
    if head[0] != 0x16 || head[5] != 0x02 {
        return Err(format!(
            "the answer through {addr} is not a ServerHello: {head:02x?}"
        ));
    }
    Ok(format!(
        "a TLS ServerHello from {target} through the relay port {port}"
    ))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["sleep"] => sleep(),
        ["pg"] => pg().map(|u| format!("logged in to Postgres as {u} with no password")),
        ["connect", target] => connect(target),
        _ => {
            eprintln!("usage: probe sleep | pg | connect <host:port>");
            std::process::exit(2)
        }
    };
    match result {
        Ok(line) => eprintln!("probe: {line}"),
        Err(e) => fail(e),
    }
}
