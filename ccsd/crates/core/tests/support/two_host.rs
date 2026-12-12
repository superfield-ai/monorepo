//! The two-container harness the hand-run host tests share: two Docker
//! containers on a private bridge network with no egress, each with its own
//! network, mount and UTS namespace, its own address, its own bind-mounted
//! 0700 directory (its disk) and its own random host identity, and the
//! evidence check that refuses a pair that is not two hosts.
//!
//! Moved here from `two_host_process.rs` (feature
//! `ccsd-m5-two-host-evidence-optional`) so `remote_seal_ssh_process.rs`
//! (feature `ccsd-operator-seal-remote-over-ssh`) runs on the same pair and
//! the same check. A test file takes it with
//! `#[path = "support/two_host.rs"] mod two_host;` beside `mod support;`.
//! Each file uses a part of it, so dead code is allowed here.
//!
//! ONE KERNEL IS SHARED by the two containers: the check names the tier
//! `two-container-local` when both report one `boot_id`.

#![allow(dead_code)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::support::LISTEN_WAIT;

pub fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

pub fn my_gid() -> u32 {
    // SAFETY: getgid cannot fail.
    unsafe { libc::getgid() }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex16(h: &str) -> [u8; 16] {
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap();
    }
    id
}

pub fn private(p: &Path) -> PathBuf {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p.to_path_buf()
}

pub fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle)
}

pub fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files(&p));
            } else if p.is_file() {
                out.push(p);
            }
        }
    }
    out
}

pub fn wait_for<T>(what: &str, within: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + within;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The build directory (`target/<profile>`): every binary the hosts run.
pub fn profile_dir() -> PathBuf {
    let me = std::env::current_exe().unwrap();
    me.parent().unwrap().parent().unwrap().to_path_buf()
}

pub fn bin(name: &str) -> String {
    let p = profile_dir().join(name);
    assert!(p.is_file(), "no {name} at {}", p.display());
    p.display().to_string()
}

pub fn docker(args: &[&str]) -> Output {
    Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("docker")
}

pub fn dk(args: &[&str]) -> String {
    let o = docker(args);
    assert!(
        o.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// What one host says about itself, read inside its container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub container: String,
    pub hostname: String,
    pub address: String,
    pub net_ns: String,
    pub mnt_ns: String,
    pub uts_ns: String,
    pub boot_id: String,
    pub kernel: String,
    pub identity: String,
    pub disk: PathBuf,
}

/// The evidence check: two hosts or not, and at which tier. Refuses a pair
/// that shares a network namespace, an address, a mount namespace, a
/// hostname, a host identity, or a disk one side can see of the other.
pub fn two_host_evidence(
    a: &Facts,
    b: &Facts,
    a_sees_b_disk: bool,
    b_sees_a_disk: bool,
) -> Result<&'static str, Vec<String>> {
    let mut why = Vec::new();
    let same = |what: &str, x: &str, y: &str, why: &mut Vec<String>| {
        if x == y {
            why.push(format!("one {what} on both sides ({x})"));
        }
    };
    same("network namespace", &a.net_ns, &b.net_ns, &mut why);
    same("network address", &a.address, &b.address, &mut why);
    same("mount namespace", &a.mnt_ns, &b.mnt_ns, &mut why);
    same("hostname", &a.hostname, &b.hostname, &mut why);
    same("host identity", &a.identity, &b.identity, &mut why);
    if a.disk == b.disk {
        why.push(format!("one disk on both sides ({})", a.disk.display()));
    }
    if a_sees_b_disk || b_sees_a_disk {
        why.push("one host can read the other's disk".into());
    }
    if !why.is_empty() {
        return Err(why);
    }
    Ok(if a.boot_id == b.boot_id {
        "two-container-local"
    } else {
        "two-vm-local"
    })
}

/// A process started inside a host with `docker exec -d`.
pub struct Proc {
    pub container: String,
    pub pidfile: PathBuf,
    pub log: PathBuf,
}

impl Proc {
    pub fn pid(&self) -> Option<String> {
        std::fs::read_to_string(&self.pidfile)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
    pub fn alive(&self) -> bool {
        let Some(pid) = self.pid() else {
            return true;
        };
        docker(&[
            "exec",
            &self.container,
            "sh",
            "-c",
            &format!("kill -0 {pid}"),
        ])
        .status
        .success()
    }
    pub fn signal(&self, sig: &str) {
        let pid = wait_for("a pid file", LISTEN_WAIT, || self.pid());
        let _ = docker(&[
            "exec",
            &self.container,
            "sh",
            "-c",
            &format!("kill {sig} {pid}"),
        ]);
        wait_for("the process to end", Duration::from_secs(60), || {
            (!self.alive()).then_some(())
        });
    }
    pub fn kill(&self) {
        self.signal("-KILL");
    }
    pub fn stop(&self) {
        self.signal("-TERM");
    }
    /// Waits for `line` in the log, or the exit of the process.
    pub fn wait_line(&self, line: &str) -> Result<(), String> {
        let end = Instant::now() + LISTEN_WAIT;
        let mut checked = Instant::now();
        loop {
            if self.log().contains(line) {
                return Ok(());
            }
            if checked.elapsed() > Duration::from_secs(1) {
                checked = Instant::now();
                if !self.alive() {
                    std::thread::sleep(Duration::from_millis(200));
                    return Err(format!("exited: {}", self.log()));
                }
            }
            if Instant::now() > end {
                return Err(format!(
                    "no {line:?} within {LISTEN_WAIT:?}: {}",
                    self.log()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Some(pid) = self.pid() {
            let _ = docker(&[
                "exec",
                &self.container,
                "sh",
                "-c",
                &format!("kill -KILL {pid}"),
            ]);
        }
    }
}

pub struct Host {
    pub container: String,
    pub root: PathBuf,
    pub ip: String,
    pub n: AtomicU32,
}

impl Host {
    pub fn p(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Starts `argv` in this host. Its stdout and stderr go to a log in this
    /// host's directory, its pid to a pid file there.
    pub fn spawn(&self, name: &str, argv: &[String], env: &[(&str, &str)]) -> Proc {
        let n = self.n.fetch_add(1, Ordering::SeqCst);
        let pidfile = self.p(&format!("{name}.{n}.pid"));
        let log = self.p(&format!("{name}.{n}.log"));
        let script = format!(
            "echo $$ > '{}'; exec \"$@\" > '{}' 2>&1",
            pidfile.display(),
            log.display()
        );
        let mut args: Vec<String> = vec!["exec".into(), "-d".into()];
        for (k, v) in env {
            args.push("-e".into());
            args.push(format!("{k}={v}"));
        }
        args.extend([
            self.container.clone(),
            "sh".into(),
            "-c".into(),
            script,
            "sh".into(),
        ]);
        args.extend(argv.iter().cloned());
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        dk(&a);
        Proc {
            container: self.container.clone(),
            pidfile,
            log,
        }
    }

    /// Runs `argv` in this host to its end: (success, stdout and stderr).
    pub fn run(&self, argv: &[String], stdin: Option<&[u8]>) -> (bool, String) {
        let mut args: Vec<String> = vec!["exec".into()];
        if stdin.is_some() {
            args.push("-i".into());
        }
        args.push(self.container.clone());
        args.extend(argv.iter().cloned());
        let mut c = Command::new("docker")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = c.stdin.take().unwrap();
        if let Some(b) = stdin {
            input.write_all(b).unwrap();
        }
        drop(input);
        let o = c.wait_with_output().unwrap();
        let mut t = String::from_utf8_lossy(&o.stdout).into_owned();
        t.push_str(&String::from_utf8_lossy(&o.stderr));
        (o.status.success(), t)
    }

    pub fn sh(&self, script: &str) -> (bool, String) {
        self.run(&["sh".into(), "-c".into(), script.into()], None)
    }

    pub fn facts(&self) -> Facts {
        let (ok, t) = self.sh(
            "hostname; readlink /proc/self/ns/net; readlink /proc/self/ns/mnt; \
             readlink /proc/self/ns/uts; cat /proc/sys/kernel/random/boot_id; uname -r",
        );
        assert!(ok, "{t}");
        let l: Vec<&str> = t.lines().collect();
        Facts {
            container: self.container.clone(),
            hostname: l[0].into(),
            address: self.ip.clone(),
            net_ns: l[1].into(),
            mnt_ns: l[2].into(),
            uts_ns: l[3].into(),
            boot_id: l[4].into(),
            kernel: l[5].into(),
            identity: std::fs::read_to_string(self.p("host-identity"))
                .unwrap()
                .trim()
                .into(),
            disk: self.root.clone(),
        }
    }

    /// Whether this host can see `path` at all.
    pub fn sees(&self, path: &Path) -> bool {
        docker(&[
            "exec",
            &self.container,
            "sh",
            "-c",
            &format!("test -e '{}'", path.display()),
        ])
        .status
        .success()
    }

    /// Every file of this host's own view, outside /proc, /sys, /dev and the
    /// read-only build directory, that holds `needle` (a printable secret).
    pub fn grep_all(&self, needle: &[u8]) -> String {
        let n = String::from_utf8_lossy(needle).into_owned();
        let profile = profile_dir()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let (_, t) = self.run(
            &[
                "grep".into(),
                "-rlsF".into(),
                "--exclude-dir=proc".into(),
                "--exclude-dir=sys".into(),
                "--exclude-dir=dev".into(),
                format!("--exclude-dir={profile}"),
                n,
                "/".into(),
            ],
            None,
        );
        t.trim().to_string()
    }

    /// A network partition: this host leaves the network.
    pub fn cut(&self, net: &str) {
        dk(&["network", "disconnect", net, &self.container]);
    }

    /// The repair: this host joins again with its own address.
    pub fn heal(&self, net: &str) {
        dk(&["network", "connect", "--ip", &self.ip, net, &self.container]);
    }
}

/// Two hosts on one private network. Dropping it removes exactly the
/// containers and the network it made.
pub struct Pair {
    pub tmp: Option<tempfile::TempDir>,
    pub net: String,
    pub a: Host,
    pub b: Host,
    pub tier: &'static str,
}

pub static SUBNET: AtomicU32 = AtomicU32::new(0);

/// What [`Pair::create`] makes.
pub struct PairSpec<'a> {
    /// The prefix of the network, container and directory names.
    pub prefix: &'a str,
    pub tag: &'a str,
    /// The image both hosts run.
    pub image: &'a str,
    /// The defeat layout: host B in host A's network namespace with host A's
    /// directory and identity.
    pub one_namespace: bool,
    /// Gives both hosts a passwd and group file that name the invoking UID
    /// and GID, for programs that look their user up (OpenSSH does).
    pub passwd: bool,
}

impl Pair {
    /// Makes the two hosts and runs the evidence check on them. A refused
    /// pair is returned with the reasons, so the caller removes it.
    pub fn create(spec: &PairSpec<'_>) -> Result<Pair, Box<(Pair, Vec<String>)>> {
        let (tag, one_namespace) = (spec.tag, spec.one_namespace);
        let prefix = spec.prefix;
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix(&format!("{prefix}-{tag}-"))
            .tempdir_in(&base)
            .unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        private(&tmp.path().join("ctl"));
        let net = format!("{prefix}-{tag}-{}", std::process::id());
        // A private subnet of its own, so a host can rejoin with its address.
        let mut subnet = String::new();
        for _ in 0..40 {
            let k = (std::process::id() + SUBNET.fetch_add(1, Ordering::SeqCst) * 7) % 200 + 20;
            subnet = format!("10.231.{k}");
            let o = docker(&[
                "network",
                "create",
                "--internal",
                "--subnet",
                &format!("{subnet}.0/24"),
                &net,
            ]);
            if o.status.success() {
                break;
            }
            subnet.clear();
        }
        assert!(!subnet.is_empty(), "no free private subnet for {net}");
        let profile = profile_dir().display().to_string();
        let user = format!("{}:{}", me(), my_gid());
        let mut etc = Vec::new();
        if spec.passwd {
            let dir = private(&tmp.path().join("etc"));
            for (name, body) in [
                (
                    "passwd",
                    format!(
                        "root:x:0:0:root:/root:/bin/sh\ntester:x:{}:{}:tester:/nonexistent:/bin/sh\n",
                        me(),
                        my_gid()
                    ),
                ),
                ("group", format!("root:x:0:\ntester:x:{}:\n", my_gid())),
            ] {
                let f = dir.join(name);
                std::fs::write(&f, body).unwrap();
                std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
                etc.push(format!("{}:/etc/{name}:ro", f.display()));
            }
        }
        let mut hosts = Vec::new();
        for (h, ip) in [("a", 10), ("b", 20)] {
            let container = format!("{net}-{h}");
            let shared = one_namespace && h == "b";
            let root = if shared {
                tmp.path().join("a")
            } else {
                private(&tmp.path().join(h))
            };
            let vol = format!("{}:{}", root.display(), root.display());
            let bins = format!("{profile}:{profile}:ro");
            let ipaddr = format!("{subnet}.{ip}");
            let hostname = format!("host-{h}");
            let netopt = format!("container:{net}-a");
            let mut args = vec!["run", "-d", "--init", "--name", &container, "--user", &user];
            if shared {
                args.extend(["--network", &netopt]);
            } else {
                args.extend(["--network", &net, "--ip", &ipaddr, "--hostname", &hostname]);
            }
            args.extend(["-v", &vol, "-v", &bins]);
            for e in &etc {
                args.extend(["-v", e.as_str()]);
            }
            args.extend([spec.image, "sleep", "infinity"]);
            dk(&args);
            let host = Host {
                container,
                root,
                ip: if shared {
                    format!("{subnet}.10")
                } else {
                    ipaddr
                },
                n: AtomicU32::new(0),
            };
            if !shared {
                // The host's own identity, made inside it.
                let (ok, t) = host.sh(&format!(
                    "head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \\n' > '{}'",
                    host.p("host-identity").display()
                ));
                assert!(ok, "{t}");
            }
            hosts.push(host);
        }
        let b = hosts.pop().unwrap();
        let a = hosts.pop().unwrap();
        let mut pair = Pair {
            tmp: Some(tmp),
            net,
            a,
            b,
            tier: "",
        };
        let (fa, fb) = (pair.a.facts(), pair.b.facts());
        let (ab, ba) = (pair.a.sees(&pair.b.root), pair.b.sees(&pair.a.root));
        let ab = ab && pair.a.root != pair.b.root;
        let ba = ba && pair.a.root != pair.b.root;
        for f in [&fa, &fb] {
            println!(
                "host {} hostname {} address {} identity {} net {} mnt {} uts {} boot_id {} kernel {} disk {}",
                f.container, f.hostname, f.address, f.identity, f.net_ns, f.mnt_ns, f.uts_ns,
                f.boot_id, f.kernel, f.disk.display()
            );
        }
        match two_host_evidence(&fa, &fb, ab, ba) {
            Ok(tier) => {
                pair.tier = tier;
                println!("two-host evidence check: ACCEPTED, tier {tier}");
                if fa.boot_id == fb.boot_id {
                    println!(
                        "one kernel is shared (boot_id {}): not separate machines",
                        fa.boot_id
                    );
                }
                Ok(pair)
            }
            Err(why) => {
                println!("two-host evidence check: REFUSED: {}", why.join("; "));
                Err(Box::new((pair, why)))
            }
        }
    }

    pub fn root(&self) -> &Path {
        self.tmp.as_ref().unwrap().path()
    }

    pub fn ctl(&self, name: &str) -> PathBuf {
        self.root().join("ctl").join(name)
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        for c in [&self.b.container, &self.a.container] {
            let _ = docker(&["rm", "-f", c]);
        }
        let _ = docker(&["network", "rm", &self.net]);
        // Sinks leave read-only files behind.
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(self.root())
            .status();
        if std::env::var_os("C2H_KEEP").is_some() {
            let kept = self.tmp.take().unwrap().keep();
            println!("kept {}", kept.display());
        }
    }
}
