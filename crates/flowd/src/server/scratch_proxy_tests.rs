//! Docker helpers for the egress-network test in `server/tests.rs`: a
//! scratch `--internal` network and a bounded echo "proxy" container on
//! it, each removed by `Drop`. Split out to keep `tests.rs` under
//! `tests/source_layout.rs`'s 2000-line cap.

pub(super) struct ScratchNetwork(String);
impl ScratchNetwork {
    pub(super) fn create(name: &str) -> Self {
        let output = std::process::Command::new("docker")
            .args(["network", "create", "--internal", name])
            .output()
            .expect("docker network create");
        assert!(output.status.success(), "{:?}", output);
        ScratchNetwork(name.to_string())
    }
}
impl Drop for ScratchNetwork {
    fn drop(&mut self) {
        let _ = std::process::Command::new("docker")
            .args(["network", "rm", &self.0])
            .output();
    }
}

pub(super) struct ScratchProxy {
    container_id: String,
}
impl ScratchProxy {
    /// A trivial echo listener: busybox's `nc`, looped to answer
    /// every connection with a fixed, valid HTTP response — attached
    /// only to `network`, the same dual-homed-onto-the-egress-network
    /// shape a real forward proxy has, minus the actual proxying
    /// (this test only needs to prove reachability and the literal
    /// `HTTP_PROXY` value, not exercise a real CONNECT/SNI-peek
    /// relay). Alpine's busybox has no `httpd` applet, only `nc`.
    pub(super) fn start(name: &str, network: &str) -> Self {
        let output = std::process::Command::new("docker")
            .args([
                "run",
                "-d",
                "--rm",
                "--network",
                network,
                "--name",
                name,
                "alpine:3",
                // `timeout` bounds the loop (600 s) when the test
                // process is killed and `Drop` never runs.
                "timeout",
                "600",
                "sh",
                "-c",
                "while true; do printf 'HTTP/1.1 200 OK\\r\\nContent-Length: \
                     13\\r\\nConnection: close\\r\\n\\r\\nok-from-proxy' | nc -l -p 8080; \
                     done",
            ])
            .output()
            .expect("docker run (scratch proxy)");
        assert!(output.status.success(), "{:?}", output);
        let container_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        ScratchProxy { container_id }
    }
}
impl Drop for ScratchProxy {
    fn drop(&mut self) {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", &self.container_id])
            .output();
    }
}
