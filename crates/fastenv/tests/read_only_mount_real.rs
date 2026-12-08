// read_only_mount_real.rs — a read-only volume mount reads a file and reaches a Unix socket that a host
// process listens on inside the volume's data directory, and refuses a write (feature
// `melt-native-read-only-volume-mounts`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "Read-only attach of a shared volume"
//   - melt/docs/design/deploy.md, "Read-only volume mounts"
//
// REAL LAUNCHER (`grant_host_*`): `launcher::ns_hold::NsHold` starts a job through the installed fastenv-ns
// under the host grant with one `Bind` of the data directory, read-only, and the job reports what it saw. It
// runs only with FASTENV_HOST_GRANT=1 on a host with the grant (ci/not-run-in-ci.tsv). Elsewhere it prints
// `not run:` and returns. Advisory developer-host evidence, never protected-runner proof.
//
// Defeat run: `grant_host_defeat_run_a_writable_bind_takes_the_write` binds the same directory writable, and
// the write the read-only run refuses succeeds.

use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

use fastenv::grant::GRANT_PATH;
use fastenv::launcher::barrier::{Held, HoldLauncher, JobDelivery, JobMounts};
use fastenv::launcher::ns_hold::NsHold;
use fastenv::ns::{self, Bind};
use fastenv::relay::AgentSpec;

const REASON: &str = "needs named prerequisites: fastenv-ns at the grant path with its \
                      AppArmor userns profile; set FASTENV_HOST_GRANT=1 on a grant host";

fn grant_host(test: &str) -> bool {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {REASON}"));
        return false;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    true
}

fn home_tmp() -> PathBuf {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    base
}

/// Run a job that reads `/vol/data`, connects to `/vol/ccsd.sock`, and tries to write `/vol/new`, with the
/// volume's data directory bound at `/vol`. Returns the job's report.
fn run(read_only: bool) -> String {
    let work = tempfile::Builder::new()
        .prefix("fe-romount-")
        .tempdir_in(home_tmp())
        .unwrap();
    let ws = work.path().join("ws");
    let scratch = work.path().join("scratch");
    let vol = work.path().join("vol");
    for d in [&ws, &scratch, &vol] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(vol.join("data"), b"shared-file").unwrap();
    // The host process: it listens inside the volume's data directory, as ccsd does with `--socket`.
    let listener = UnixListener::bind(vol.join("ccsd.sock")).unwrap();
    let server = std::thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let _ = s.write_all(b"pong-from-host");
        }
    });

    let mut launcher = NsHold::observe(GRANT_PATH, ws.clone(), scratch.clone());
    launcher.host_binds = ["/usr", "/bin", "/lib", "/lib64"]
        .iter()
        .filter(|p| Path::new(p).exists())
        .map(|p| Bind {
            source: PathBuf::from(p),
            target: PathBuf::from(p),
            read_only: true,
        })
        .collect();
    let mounts = JobMounts {
        root: None,
        binds: vec![Bind {
            source: vol.clone(),
            target: PathBuf::from("/vol"),
            read_only,
        }],
    };
    let script = "{ echo \"file=$(cat /vol/data)\"; \
                  echo \"socket=$(python3 -c 'import socket;s=socket.socket(socket.AF_UNIX);s.connect(\"/vol/ccsd.sock\");print(s.recv(64).decode())' 2>&1)\"; \
                  (echo x > /vol/new) 2>/dev/null; echo \"write=$?\"; } > /workspace/seen";
    let argv: Vec<String> = ["/bin/sh", "-c", script].map(String::from).to_vec();
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let (read, mut write) = unsafe {
        (
            OwnedFd::from_raw_fd(fds[0]),
            std::fs::File::from_raw_fd(fds[1]),
        )
    };
    let held: Held = launcher
        .prepare_delivered(
            &argv,
            read,
            Vec::new(),
            &AgentSpec::default(),
            &mounts,
            &JobDelivery::default(),
        )
        .expect("the real launcher holds a job with a volume bind");
    write.write_all(&[ns::BARRIER_RELEASE]).unwrap();
    drop(write);
    let code = (held.wait)();
    let report = std::fs::read_to_string(ws.join("seen")).unwrap_or_default();
    let wrote = vol.join("new").exists();
    let _ = server.join();
    assert_eq!(code, 0, "the job failed: {report}");
    format!(
        "{report}hostfile={}\n",
        if wrote { "created" } else { "absent" }
    )
}

#[test]
fn grant_host_a_read_only_mount_reads_a_file_reaches_a_host_socket_and_refuses_a_write() {
    let name =
        "grant_host_a_read_only_mount_reads_a_file_reaches_a_host_socket_and_refuses_a_write";
    if !grant_host(name) {
        return;
    }
    let r = run(true);
    assert!(r.contains("file=shared-file\n"), "{r}");
    assert!(r.contains("socket=pong-from-host\n"), "{r}");
    assert!(r.contains("write=") && !r.contains("write=0\n"), "{r}");
    assert!(r.contains("hostfile=absent\n"), "{r}");
}

/// Defeat run: the same directory bound writable takes the write.
#[test]
fn grant_host_defeat_run_a_writable_bind_takes_the_write() {
    let name = "grant_host_defeat_run_a_writable_bind_takes_the_write";
    if !grant_host(name) {
        return;
    }
    let r = run(false);
    assert!(
        r.contains("write=0\n") && r.contains("hostfile=created\n"),
        "{r}"
    );
}
