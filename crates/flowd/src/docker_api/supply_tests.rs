//! `docker-api-images-from-node-registry`: what a run's `docker_api.images`
//! resolve to, with a fake daemon. The live pull is in
//! `server/docker_api_tests.rs`.

use super::supply::supply;
use super::wiring::RegistrySetup;
use super::DockerApiNodeConfig;
use crate::oci_registry::OciRegistryNodeConfig;
use forge_oci::{Digest, Pin};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

fn digest() -> String {
    format!("sha256:{}", "e".repeat(64))
}

fn pinned() -> String {
    format!("docker.io/library/alpine@{}", digest())
}

fn registry(stocked: bool) -> RegistrySetup {
    RegistrySetup {
        store: "/unused".into(),
        pins: if stocked {
            vec![Pin {
                repository: "library/alpine".into(),
                digest: Digest::parse(&digest()).unwrap(),
            }]
        } else {
            vec![]
        },
        host: "127.0.0.1:5005".into(),
        server: None,
    }
}

fn images() -> BTreeMap<String, String> {
    [("alpine:3".to_string(), pinned())].into()
}

/// A daemon that holds `held`, and records what was pulled.
struct FakeDaemon {
    held: RefCell<BTreeSet<String>>,
    pulled: RefCell<Vec<String>>,
    pull_ok: bool,
}

impl FakeDaemon {
    fn new(held: &[&str], pull_ok: bool) -> Self {
        FakeDaemon {
            held: RefCell::new(held.iter().map(|s| s.to_string()).collect()),
            pulled: RefCell::new(vec![]),
            pull_ok,
        }
    }

    fn present(&self, reference: &str) -> Result<bool, String> {
        Ok(self.held.borrow().contains(reference))
    }

    fn pull(&self, reference: &str) -> Result<(), String> {
        self.pulled.borrow_mut().push(reference.to_string());
        if self.pull_ok {
            self.held.borrow_mut().insert(reference.to_string());
            Ok(())
        } else {
            Err("pull refused".to_string())
        }
    }

    fn run(&self, registry: Option<&RegistrySetup>) -> Result<BTreeMap<String, String>, String> {
        supply(&images(), registry, &|r| self.present(r), &|r| self.pull(r))
    }
}

#[test]
fn a_digest_the_host_holds_is_used_as_it_is_and_never_pulled() {
    let daemon = FakeDaemon::new(&[&pinned()], true);
    let local = daemon.run(None).unwrap();
    assert_eq!(local["alpine:3"], pinned());
    assert!(daemon.pulled.borrow().is_empty());
}

#[test]
fn an_absent_digest_is_pulled_from_the_node_registry_under_the_name_it_is_served() {
    let daemon = FakeDaemon::new(&[], true);
    let local = daemon.run(Some(&registry(true))).unwrap();
    let served = format!("127.0.0.1:5005/library/alpine@{}", digest());
    assert_eq!(*daemon.pulled.borrow(), vec![served.clone()]);
    // The job's reference is rewritten to the pulled name, not the upstream one.
    assert_eq!(local["alpine:3"], served);
}

#[test]
fn an_image_the_registry_already_pulled_is_not_pulled_again() {
    let served = format!("127.0.0.1:5005/library/alpine@{}", digest());
    let daemon = FakeDaemon::new(&[&served], true);
    let local = daemon.run(Some(&registry(true))).unwrap();
    assert_eq!(local["alpine:3"], served);
    assert!(daemon.pulled.borrow().is_empty());
}

#[test]
fn an_absent_digest_with_the_registry_off_is_refused_by_name() {
    let daemon = FakeDaemon::new(&[], true);
    let refusal = daemon.run(None).unwrap_err();
    assert!(refusal.contains("docker_api.images alpine:3"), "{refusal}");
    assert!(refusal.contains("hosts no OCI registry"), "{refusal}");
    assert!(daemon.pulled.borrow().is_empty());
}

#[test]
fn an_absent_digest_the_registry_has_not_stocked_is_refused_by_name() {
    let daemon = FakeDaemon::new(&[], true);
    let refusal = daemon.run(Some(&registry(false))).unwrap_err();
    assert!(refusal.contains("docker_api.images alpine:3"), "{refusal}");
    assert!(refusal.contains("has not stocked"), "{refusal}");
    assert!(daemon.pulled.borrow().is_empty());
}

#[test]
fn a_failed_pull_refuses_the_run_and_names_the_image() {
    let daemon = FakeDaemon::new(&[], false);
    let refusal = daemon.run(Some(&registry(true))).unwrap_err();
    assert_eq!(refusal, "pull refused");
    assert_eq!(daemon.pulled.borrow().len(), 1);
}

#[test]
fn a_pull_the_daemon_does_not_keep_is_refused() {
    // The daemon accepts the pull but never holds the reference.
    let daemon = FakeDaemon::new(&[], true);
    let refusal = supply(&images(), Some(&registry(true)), &|_| Ok(false), &|r| {
        daemon.pull(r)
    })
    .unwrap_err();
    assert!(refusal.contains("does not hold"), "{refusal}");
}

#[test]
fn a_registry_name_in_docker_api_images_takes_the_registry_pinned_digest() {
    let mut node = DockerApiNodeConfig {
        images: [("alpine:3".to_string(), "alpine:3".to_string())].into(),
        ..Default::default()
    };
    let oci = OciRegistryNodeConfig {
        images: [("alpine:3".to_string(), pinned())].into(),
        ..Default::default()
    };
    node.resolve_registry_names(Some(&oci));
    assert_eq!(node.images["alpine:3"], pinned());
    assert!(node.validate().is_ok());
}

#[test]
fn a_name_that_is_neither_a_digest_nor_a_registry_entry_is_refused() {
    let mut node = DockerApiNodeConfig {
        images: [("alpine:3".to_string(), "alpine:3".to_string())].into(),
        ..Default::default()
    };
    let oci = OciRegistryNodeConfig::default();
    node.resolve_registry_names(Some(&oci));
    let refusal = node.validate().unwrap_err();
    assert!(
        refusal.contains("names no oci_registry.images entry"),
        "{refusal}"
    );
}

#[test]
fn a_registry_name_is_refused_when_the_node_hosts_no_registry() {
    let mut node = DockerApiNodeConfig {
        images: [("alpine:3".to_string(), "alpine:3".to_string())].into(),
        ..Default::default()
    };
    node.resolve_registry_names(None);
    assert!(node.validate().is_err());
}
