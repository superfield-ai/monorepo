//! An `InferenceClient` built on a melt-http client with an outside egress map completes a call against a TLS model
//! endpoint at an outside `.test` host (feature `melt-http-outside-egress-connects-through-relay-port`;
//! melt/docs/design/http.md, "Client"). The map points the host at the loopback port the endpoint listens on, where
//! the relay agent would listen inside a job. `InferenceClient::new` takes the caller's client, so nothing in
//! melt-inference changes: the URL, the TLS name and the `Host` the endpoint sees stay the real host's. The relay
//! itself is proven in melt-http's `tests/outside_egress.rs`.
//!
//! The certificate authority and the endpoint's leaf for `model.ai.test` are made with `openssl` for each run, as
//! melt-http's own tests do, so this test adds no dependency.

mod common;

use std::process::Command;
use std::sync::{Arc, Mutex};

use common::{message, resource, RATES, SENTINEL_KEY};
use melt_http::header::{HeaderValue, CONTENT_TYPE};
use melt_http::{full, OutsideEgress, Router, Server, TlsConfig};
use melt_inference::{
    ApiKey, ClientConfig, InferenceClient, InferenceError, InferenceRequest, ReferenceProvider,
    StaticKey,
};

const HOST: &str = "model.ai.test";

/// A CA and a leaf for `HOST`, made with openssl under cargo's per-target temporary directory.
fn certs() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let dir = std::path::Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!("melt-inference-oe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("openssl")
            .args(args)
            .current_dir(&dir)
            .output()
            .expect("openssl runs");
        assert!(
            out.status.success(),
            "openssl {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let ec = [
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
    ];
    run(&[
        &["req", "-x509"][..],
        &ec,
        &[
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
            "-days",
            "2",
            "-subj",
            "/CN=melt-inference-oe-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign",
        ],
    ]
    .concat());
    run(&[
        &["req"][..],
        &ec,
        &[
            "-keyout",
            "leaf.key",
            "-out",
            "leaf.csr",
            "-subj",
            &format!("/CN={HOST}"),
        ],
    ]
    .concat());
    std::fs::write(
        dir.join("ext.cnf"),
        format!("subjectAltName=DNS:{HOST}\nbasicConstraints=CA:FALSE\n"),
    )
    .unwrap();
    run(&[
        "x509",
        "-req",
        "-in",
        "leaf.csr",
        "-CA",
        "ca.pem",
        "-CAkey",
        "ca.key",
        "-CAcreateserial",
        "-out",
        "leaf.pem",
        "-days",
        "2",
        "-extfile",
        "ext.cnf",
    ]);
    let read = |n: &str| std::fs::read(dir.join(n)).unwrap();
    let got = (read("ca.pem"), read("leaf.pem"), read("leaf.key"));
    let _ = std::fs::remove_dir_all(&dir);
    got
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_inference_call_on_a_mapped_client_reaches_a_tls_endpoint_at_an_outside_host() {
    let (ca, leaf, key) = certs();
    // The authority each request named: the `Host` header, or the HTTP/2 `:authority`.
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let s = seen.clone();
    let router = Router::new().post("/*rest", move |req: melt_http::Request| {
        let s = s.clone();
        async move {
            let authority = req
                .head
                .headers
                .get("host")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
                .or_else(|| req.head.uri.authority().map(|a| a.to_string()))
                .unwrap_or_default();
            s.lock().unwrap().push(authority);
            let mut resp = melt_http::Response::new(full(message("answer", 3, 2).to_string()));
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            resp
        }
    });
    let server = Server::new(router)
        .tls(TlsConfig::from_pem(&leaf, &key).unwrap())
        .drain_timeout(std::time::Duration::from_millis(100));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listen = listener.local_addr().unwrap().port();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let _ = server
            .serve(listener, async {
                let _ = stopped.await;
            })
            .await;
    });

    // The endpoint's URL names the outside host on 443; only the map knows the loopback port.
    let map = OutsideEgress::parse(&format!("{HOST}:443={listen}")).unwrap();
    let mapped = melt_http::Client::builder()
        .trust_pem(&ca)
        .unwrap()
        .outside_egress(map)
        .build();
    let cfg = ClientConfig::new(
        format!("https://{HOST}"),
        common::BIG_CAP,
        RATES,
        resource(),
    );
    let client = InferenceClient::new(
        mapped,
        ReferenceProvider::new(),
        StaticKey(ApiKey::new(SENTINEL_KEY)),
        cfg.clone(),
    );
    let done = client
        .call(InferenceRequest::new("model-a", "q", 10))
        .await
        .expect("one call through the mapped client");
    assert_eq!(done.text, "answer");
    assert_eq!(seen.lock().unwrap().as_slice(), [HOST.to_string()]);

    // An undeclared host on the same mapped client is refused before any connect, and not retried.
    let refused = InferenceClient::new(
        melt_http::Client::builder()
            .trust_pem(&ca)
            .unwrap()
            .outside_egress(OutsideEgress::parse(&format!("other.ai.test:443={listen}")).unwrap())
            .build(),
        ReferenceProvider::new(),
        StaticKey(ApiKey::new(SENTINEL_KEY)),
        cfg,
    );
    match refused
        .call(InferenceRequest::new("model-a", "q", 10))
        .await
    {
        Err(InferenceError::InvalidRequest(m)) => {
            assert!(m.contains("model.ai.test:443"), "{m}")
        }
        other => panic!("expected InvalidRequest, got {:?}", other.map(|c| c.text)),
    }
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the refused call sent nothing"
    );
    let _ = stop.send(());
    let _ = task.await;
}
