//! `forge-oci-serve --store <dir> --listen <addr:port> --pin <repo@sha256:...>...`
//!
//! The node OCI registry's server (`docs/technical/ci-node-oci-registry.md`).
//! flowd runs it in a per-run container on an isolated network, and serves
//! the same code in-process on its loopback listener. It reads the store and
//! never writes it.

use forge_oci::serve::{serve, Registry};
use forge_oci::{Access, Pin, Store};
use std::sync::Arc;

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut store, mut listen, mut pins) = (None, None, Vec::new());
    while let Some(flag) = args.next() {
        let value = args.next();
        match (flag.as_str(), value) {
            ("--store", Some(v)) => store = Some(v),
            ("--listen", Some(v)) => listen = Some(v),
            ("--pin", Some(v)) => match Pin::parse(&v) {
                Ok(p) => pins.push(p),
                Err(e) => fail(&e),
            },
            ("--version", _) => {
                println!(
                    "forge-oci-serve {} ({}) · by superfield.co",
                    env!("CARGO_PKG_VERSION"),
                    env!("FORGE_GIT_COMMIT")
                );
                return;
            }
            (other, _) => fail(&format!("unknown or incomplete argument {other}")),
        }
    }
    let (Some(store), Some(listen)) = (store, listen) else {
        fail(
            "usage: forge-oci-serve --store <dir> --listen <addr:port> --pin <repo@sha256:...>...",
        );
    };
    let store = Store::new(std::path::Path::new(&store));
    let access = Access::compute(&store, &pins);
    let listener = std::net::TcpListener::bind(&listen)
        .unwrap_or_else(|e| fail(&format!("cannot listen on {listen}: {e}")));
    eprintln!("forge-oci-serve: serving {} pin(s) on {listen}", pins.len());
    serve(listener, Arc::new(Registry::new(store, access)));
}

fn fail(why: &str) -> ! {
    eprintln!("forge-oci-serve: {why}");
    std::process::exit(2);
}
