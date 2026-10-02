//! Proves the API reaches its Git worker over QUIC, and that the worker is a separate process
//! with no token. Linux only, because it reads /proc.
#![cfg(target_os = "linux")]

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Api {
    child: Child,
    port: u16,
    dir: std::path::PathBuf,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn request(port: u16, raw: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

/// Mint an agent token with the bootstrap token, over the real edge.
fn mint(port: u16, scopes: &str) -> String {
    let body = format!("{{\"sub\":\"tester\",\"scopes\":[{scopes}]}}");
    let res = request(
        port,
        &format!(
            "POST /v1/tokens HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(res.starts_with("HTTP/1.1 201"), "{res}");
    let start = res.find("\"token\":\"").expect("a token in the reply") + 9;
    res[start..].split('"').next().unwrap().to_string()
}

fn start() -> Api {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let dir = std::env::temp_dir().join(format!("platform-link-{}-{port}", std::process::id()));
    let child = Command::new(env!("CARGO_BIN_EXE_superfield-platform"))
        .env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_BIND", format!("127.0.0.1:{port}"))
        .env("PLATFORM_DATA_DIR", &dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let api = Api { child, port, dir };
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return api;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("API did not start");
}

fn children_of(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .flatten()
    {
        let path = task.path().join("children");
        if let Ok(text) = std::fs::read_to_string(path) {
            out.extend(
                text.split_whitespace()
                    .filter_map(|p| p.parse::<u32>().ok()),
            );
        }
    }
    out
}

fn socket_inodes(pid: u32) -> HashSet<String> {
    let mut set = HashSet::new();
    for fd in std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
    {
        if let Ok(target) = std::fs::read_link(fd.path()) {
            let t = target.to_string_lossy().into_owned();
            if let Some(inode) = t.strip_prefix("socket:[").and_then(|s| s.strip_suffix(']')) {
                set.insert(inode.to_string());
            }
        }
    }
    set
}

/// Inodes of sockets in /proc/net/<table>. When `listen_only`, only TCP LISTEN (state 0A).
fn table_inodes(table: &str, listen_only: bool) -> HashSet<String> {
    let text = std::fs::read_to_string(format!("/proc/net/{table}")).unwrap_or_default();
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if listen_only && f.get(3) != Some(&"0A") {
                return None;
            }
            f.get(9).map(|s| s.to_string())
        })
        .collect()
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| !s.contains(") Z "))
        .unwrap_or(false)
}

#[test]
fn api_reaches_a_separate_tokenless_worker_over_quic() {
    let api = start();
    let api_pid = api.child.id();

    // Creating a repository is the worker's job. The 201 proves the call crossed the link.
    let token = mint(api.port, "\"repo:create\",\"git:read\"");
    let created = request(
        api.port,
        &format!(
            "POST /v1/repos HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 29\r\n\r\n{{\"owner\":\"acme\",\"name\":\"link\"}}"
        ),
    );
    assert!(created.starts_with("HTTP/1.1 201"), "{created}");
    assert!(api.dir.join("repos/acme/link.git/HEAD").is_file());

    let workers: Vec<u32> = children_of(api_pid)
        .into_iter()
        .filter(|p| {
            std::fs::read(format!("/proc/{p}/cmdline"))
                .map(|c| String::from_utf8_lossy(&c).contains("worker"))
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(workers.len(), 1, "one worker process under the API");
    let worker = workers[0];

    let env = std::fs::read(format!("/proc/{worker}/environ")).unwrap();
    assert!(
        !String::from_utf8_lossy(&env).contains("PLATFORM_TOKEN"),
        "the worker must not hold the API token"
    );

    // The worker listens on UDP (QUIC) and has no TCP listener at all.
    let held = socket_inodes(worker);
    let udp = table_inodes("udp", false);
    let tcp_listen = table_inodes("tcp", true);
    assert!(
        held.iter().any(|i| udp.contains(i)),
        "worker holds a UDP socket"
    );
    assert!(
        !held.iter().any(|i| tcp_listen.contains(i)),
        "worker must not listen on TCP"
    );

    // Without the token the edge refuses before the worker is reached.
    let denied = request(api.port, "GET /git/acme/link.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n");
    assert!(denied.starts_with("HTTP/1.1 401"), "{denied}");

    // When the API goes away, the worker goes with it.
    drop(api);
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!alive(worker), "worker must exit with the API");
}
