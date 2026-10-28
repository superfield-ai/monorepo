//! The hosted ingress half of the Stage 3 release barrier (`docs/engineering-strategy.md`, Stage 3 exit; the
//! `platform-hosted-ingress-acceptance` feature). Platform runs on a host through `melt deploy`, as the deploy test
//! proves over plain HTTP on loopback. This test runs the same release with the API edge over TLS, with a
//! certificate and an authority this run makes, and it reaches the deployed edge the way a client does.
//!
//! 1. Postgres runs from melt-runtime's `testpg`, and `melt init-host` makes the roles.
//! 2. `melt deploy` seeds the schema in a job, then starts the edge with its certificate and key mounted as files.
//! 3. The edge answers `/health` to a client that trusts the run's authority, over https.
//! 4. A client that trusts another authority is refused, and plain HTTP to the TLS listener gets no answer.
//! 5. A real `git` client creates, pushes, and clones a repository through the TLS edge, with its authority named
//!    by `http.sslCAInfo` and verification on.
//!
//! The four Stage 3 criteria run against this same kind of deployed edge in `stage3_acceptance.rs`. This file
//! proves the edge's TLS and its refusals alone.
//!
//! The test runs as an ordinary user, on the unprivileged tier, and never skips. See `deploy.rs` for the tier.

mod common;
#[path = "common/deployed.rs"]
mod deployed;
#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use std::fs;

use deployed::*;
use melt_runtime::Digest;
use support::*;

#[test]
fn the_deployed_edge_serves_tls_and_refuses_a_client_that_does_not_trust_it() {
    let h = Host::new_tls();
    let work = h.dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let Secrets {
        admin,
        token,
        app_password,
    } = init_host(&h);

    // The release: a seed job, then the TLS edge. The edge's health check is a TCP connect, since it does not
    // speak TLS, and the probe's own deadline still applies.
    let image: Digest = write_image(&h.layout, &platform_image("1")).digest;
    let spec = h.spec(
        "platform-1",
        &h.seed_job(&image, &admin),
        &[h.edge(&image, &app_password, &token, "")],
    );
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(run.text.contains("job seed: done"), "{}", run.text);
    assert!(
        run.text.contains("release platform-1 is running"),
        "{}",
        run.text
    );
    let (state, _, current) = h.service(&spec, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image.to_string().as_str())
    );

    // 3. The edge answers over https to a client that trusts the run's authority.
    let tls = h.tls.as_ref().expect("the TLS host has a certificate");
    let base = h.base();
    assert!(base.starts_with("https://"), "{base}");
    let (status, body) = exchange(&base, Some(&tls.ca), "GET", "/health", "", "")
        .unwrap_or_else(|e| panic!("https /health with the run's authority: {e}"));
    assert_eq!(status, 200, "{body}");

    // 4. A client that trusts another authority is refused before any request is answered.
    let other_dir = h.dir.join("other-authority");
    fs::create_dir_all(&other_dir).unwrap();
    let other = throwaway_tls(&other_dir);
    let refused = exchange(&base, Some(&other.ca), "GET", "/health", "", "");
    assert!(
        refused.is_err(),
        "a client that trusts another authority reached the edge: {refused:?}"
    );

    // Plain HTTP to the TLS listener gets no HTTP answer at all. The edge drops a client that does not speak
    // TLS as soon as it reads the first bytes, so the client may see the connection closed or reset. Both are
    // that refusal, as long as the listener is still up. A reply with an HTTP status line is not.
    match try_request(h.edge_port, "GET", "/health", "", "") {
        Ok((status, body)) => assert_eq!(
            status, 0,
            "plain HTTP got an HTTP answer from the TLS edge: {status} {body}"
        ),
        Err(e) => assert!(
            e.closed_by_the_edge() && e.listening.is_ok(),
            "plain HTTP to the TLS edge was not refused by a live listener: {e}"
        ),
    }

    // 5. Git over TLS: create, push, and clone back through the deployed edge.
    let agent = push_and_clone(&base, Some(&tls.ca), &work, "ingress", "over tls\n");
    assert!(!agent.is_empty());

    h.stop(&spec);
}
