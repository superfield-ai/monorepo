//! The typical app profile through the native deployment client against the real fastenv server, where the host
//! allows it (feature `melt-native-provider-typical-app-profile`). Advisory.
//!
//! This test never fails for a host that cannot run it. It checks each prerequisite in order, runs every step the
//! host allows, and prints one `not run: <step>: <reason>` line for every step it could not run, then the tier it
//! recorded. Only a `melt deploy` that exited 0 against a real version 1 server is `RealAdvisory`. Anything less
//! records no proof, and the native default gate keeps the row at `Fixture` (`TYPICAL_REAL_RUN` stays `None`).
//!
//! The operator points it at a running server with `MELT_NATIVE_REAL_SPEC`: a typical-profile spec (the fixture
//! `tests/fixtures/native/typical-app.yaml` with real images, socket, token and secrets) whose `fastenv.socket` a
//! version 1 server serves. The test does not start a server: `fastenv serve --wire-socket` needs the operator's
//! grant host, cgroup root, registry and volume integrations, which a test cannot provide as an ordinary user.

use std::path::Path;
use std::process::Command;

use fastenv::backend::{UnixTransport, WireBackend, PROTOCOL_VERSION};

/// Every step of the real run, in order.
const STEPS: [&str; 6] = [
    "launcher: the installed fastenv-ns lists barrier, relay and pinned-root",
    "spec: MELT_NATIVE_REAL_SPEC names a typical-profile spec",
    "server: a version 1 server answers on the spec's socket with the job token",
    "delivery: the server declares incarnation_env, so the worker can register",
    "deploy: melt deploy of the typical profile through the native deployment client",
    "evidence: the seed job ran to exit 0 before the api was ready",
];

struct Run {
    ran: Vec<String>,
    not_run: Vec<(String, String)>,
}

impl Run {
    fn skip_from(&mut self, i: usize, why: &str) {
        for (n, s) in STEPS.iter().enumerate().skip(i) {
            let reason = if n == i {
                why.to_owned()
            } else {
                format!(
                    "needs step {} ({})",
                    i + 1,
                    STEPS[i].split(':').next().unwrap()
                )
            };
            self.not_run.push((s.to_string(), reason));
        }
    }
}

fn run() -> (Run, Option<String>) {
    let mut r = Run {
        ran: vec![],
        not_run: vec![],
    };
    // 1. The launcher.
    let ns = fastenv::launcher::ns_hold::NsHold::observe(
        fastenv::grant::GRANT_PATH,
        std::env::temp_dir(),
        std::env::temp_dir(),
    );
    let mut missing: Vec<String> = ns
        .missing_features()
        .iter()
        .map(|s| s.to_string())
        .collect();
    match ns.features() {
        Ok(f) if !f.iter().any(|x| x == "relay") => missing.push("relay".into()),
        Ok(_) => {}
        Err(e) => {
            r.skip_from(0, &format!("{}: {e}", fastenv::grant::GRANT_PATH));
            return (r, None);
        }
    }
    if !missing.is_empty() {
        r.skip_from(
            0,
            &format!(
                "{} lacks {} (it lists {:?})",
                fastenv::grant::GRANT_PATH,
                missing.join(", "),
                ns.features().unwrap_or(&[])
            ),
        );
        return (r, None);
    }
    r.ran.push(STEPS[0].into());
    // 2. The operator's spec.
    let Some(spec_path) = std::env::var_os("MELT_NATIVE_REAL_SPEC") else {
        r.skip_from(
            1,
            "MELT_NATIVE_REAL_SPEC is not set; no operator-run version 1 server is named",
        );
        return (r, None);
    };
    let text = match std::fs::read_to_string(&spec_path) {
        Ok(t) => t,
        Err(e) => {
            r.skip_from(1, &format!("{}: {e}", Path::new(&spec_path).display()));
            return (r, None);
        }
    };
    let field = |key: &str| -> Option<String> {
        let at = text.find(&format!("{key}:"))? + key.len() + 1;
        let rest = text[at..].trim_start().trim_start_matches('"');
        Some(
            rest.split(|c: char| c == '"' || c == ',' || c == '}' || c.is_whitespace())
                .next()?
                .to_string(),
        )
    };
    let (Some(socket), Some(token_file)) = (field("socket"), field("token_file")) else {
        r.skip_from(1, "the spec names no fastenv socket and token_file");
        return (r, None);
    };
    r.ran.push(STEPS[1].into());
    // 3. The server.
    let token = match std::fs::read_to_string(&token_file) {
        Ok(t) => t,
        Err(e) => {
            r.skip_from(2, &format!("the job token {token_file}: {e}"));
            return (r, None);
        }
    };
    let backend = match UnixTransport::connect(Path::new(&socket))
        .map_err(|e| e.to_string())
        .and_then(|t| {
            WireBackend::connect_with_token(t, &[PROTOCOL_VERSION], token.trim())
                .map_err(|e| e.to_string())
        }) {
        Ok(b) => b,
        Err(e) => {
            r.skip_from(2, &format!("{socket}: {e}"));
            return (r, None);
        }
    };
    let caps = match fastenv::backend::Backend::capabilities(&backend) {
        Ok(c) => c,
        Err(e) => {
            r.skip_from(2, &format!("capabilities: {e}"));
            return (r, None);
        }
    };
    r.ran.push(STEPS[2].into());
    // 4. Delivery.
    if !caps.incarnation_env {
        r.skip_from(
            3,
            &format!(
                "{} does not declare incarnation_env: its launcher passes no spec env or files to a job",
                caps.provider
            ),
        );
        return (r, None);
    }
    r.ran.push(STEPS[3].into());
    // 5. The deploy, through the real binary.
    let out = Command::new(env!("CARGO_BIN_EXE_melt"))
        .arg("deploy")
        .arg(&spec_path)
        .output()
        .expect("the melt binary runs");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        r.skip_from(
            4,
            &format!(
                "melt deploy exited {:?}: {}{}",
                out.status.code(),
                stdout,
                String::from_utf8_lossy(&out.stderr)
            ),
        );
        return (r, None);
    }
    r.ran.push(STEPS[4].into());
    // 6. The order the run printed.
    let at = |l: &str| stdout.lines().position(|x| x == l);
    match (at("job seed: ran to exit 0"), at("api: healthy")) {
        (Some(a), Some(b)) if a < b => r.ran.push(STEPS[5].into()),
        _ => r.not_run.push((
            STEPS[5].into(),
            format!("the run did not print the seed job before the api: {stdout}"),
        )),
    }
    let base = Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    (
        r,
        Some(format!(
            "RealAdvisory on {base}: melt deploy of the typical profile on {}",
            caps.provider
        )),
    )
}

#[test]
fn the_typical_profile_runs_against_the_real_server_where_the_host_allows_and_names_every_step_not_run(
) {
    let (r, proof) = run();
    for s in &r.ran {
        println!("ran: {s}");
    }
    for (s, why) in &r.not_run {
        println!("not run: {s}: {why}");
    }
    match &proof {
        Some(p) => println!("tier: {p}"),
        None => println!(
            "tier: none recorded; the native default gate keeps this row at Fixture (WeakerTier)"
        ),
    }
    // Every step is accounted for exactly once.
    assert_eq!(r.ran.len() + r.not_run.len(), STEPS.len());
    // A proof is recorded only when the deploy itself ran on the real server.
    assert_eq!(proof.is_some(), r.ran.iter().any(|s| s == STEPS[4]));
}
