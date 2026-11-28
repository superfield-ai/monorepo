//! What the tests of both binaries share: a Postgres of their own from `melt_runtime::testpg`, a PKI and a wait.

use std::time::{Duration, Instant};

use melt_core::Config;
use melt_runtime::testpg::{self, TestPg, DATABASE, USER};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};

/// A Postgres server this test alone uses, because the tests create roles.
pub struct Db {
    pub pg: TestPg,
}

impl Db {
    pub fn start() -> Db {
        Db {
            pg: testpg::start(),
        }
    }

    /// The settings `melt-pg` reads, for `user` through loopback port `port`.
    pub fn env(&self, user: &str, password: &str, port: u16, extra: &[(&str, &str)]) -> Config {
        let mut pairs = vec![
            ("MELT_DB_CREDENTIALS", "ccsd-env-lower-security".to_owned()),
            ("MELT_DB_HOST", self.pg.host.to_owned()),
            ("MELT_DB_PORT", port.to_string()),
            ("MELT_DB_USER", user.to_owned()),
            ("MELT_DB_PASSWORD", password.to_owned()),
            ("MELT_DB_NAME", DATABASE.to_owned()),
        ];
        pairs.extend(extra.iter().map(|(k, v)| (*k, (*v).to_owned())));
        Config::from_pairs(pairs)
    }

    /// The settings of the cluster's administrator.
    pub fn admin(&self) -> Config {
        self.env(USER, &self.pg.password, self.pg.port, &[])
    }
}

/// One certificate authority and the certificates it issues.
pub struct Pki {
    pub ca_pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl Pki {
    pub fn new() -> Pki {
        let key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        ca.distinguished_name.push(DnType::CommonName, "test-ca");
        let ca_pem = ca.self_signed(&key).unwrap().pem();
        Pki {
            ca_pem,
            issuer: Issuer::new(ca, key),
        }
    }

    /// A certificate for `name`, valid as a server and a client: `(certificate PEM, key PEM)`.
    pub fn issue(&self, name: &str) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(vec!["api.internal".to_owned()]).unwrap();
        p.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        p.distinguished_name.push(DnType::CommonName, name);
        let cert = p.signed_by(&key, &self.issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    pub fn identity(&self, name: &str) -> melt_quic::Identity {
        let (cert, key) = self.issue(name);
        melt_quic::Identity::from_pem(cert.as_bytes(), key.as_bytes()).unwrap()
    }

    pub fn trust(&self) -> melt_quic::Trust {
        melt_quic::Trust::from_ca_pem(self.ca_pem.as_bytes()).unwrap()
    }
}

/// Wait up to `secs` for `done`.
pub fn until(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}
