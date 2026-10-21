//! Where the API edge listens, and whether it speaks TLS (`docs/architecture.md`, "Edge listener and TLS").
//!
//! The address comes from `PLATFORM_BIND`. The certificate chain and key come from `PLATFORM_TLS_CERT` and
//! `PLATFORM_TLS_KEY`, two PEM file paths. melt-http serves TLS through rustls. Platform writes no TLS.
//! Plain HTTP is served on a loopback address only. A server asked to bind any other address without a
//! certificate refuses to start.

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use melt_http::TlsConfig;

const DEFAULT_BIND: &str = "127.0.0.1:8080";

/// The edge's listener settings, checked whole before anything binds.
pub struct Listen {
    pub bind: SocketAddr,
    /// `None` serves plain HTTP. Only a loopback `bind` may have `None`.
    pub tls: Option<TlsConfig>,
}

impl Listen {
    /// `https` with TLS, `http` without.
    pub fn scheme(&self) -> &'static str {
        if self.tls.is_some() {
            "https"
        } else {
            "http"
        }
    }
}

/// Read `PLATFORM_BIND`, `PLATFORM_TLS_CERT`, and `PLATFORM_TLS_KEY`.
pub fn from_env() -> Result<Listen, String> {
    let bind = std::env::var("PLATFORM_BIND").ok();
    // A path under a mount is read at its host path on a tier with no mount namespace (`melt_core::mount`).
    let file =
        |k: &str| std::env::var_os(k).map(|v| melt_core::mount::host_path_env(Path::new(&v)));
    let cert = file("PLATFORM_TLS_CERT");
    let key = file("PLATFORM_TLS_KEY");
    decide(bind.as_deref(), cert.as_deref(), key.as_deref())
}

fn decide(bind: Option<&str>, cert: Option<&Path>, key: Option<&Path>) -> Result<Listen, String> {
    let text = bind.unwrap_or(DEFAULT_BIND);
    let bind: SocketAddr = text
        .parse()
        .map_err(|_| format!("PLATFORM_BIND is not an address and port: {text}"))?;
    let tls = match (cert, key) {
        (None, None) => None,
        (Some(cert), Some(key)) => Some(load(cert, key)?),
        _ => {
            return Err("PLATFORM_TLS_CERT and PLATFORM_TLS_KEY must be set together".into());
        }
    };
    if tls.is_none() && !bind.ip().is_loopback() {
        return Err(format!(
            "{bind} is not a loopback address. Plain HTTP is served on loopback only. Set PLATFORM_TLS_CERT and PLATFORM_TLS_KEY to serve TLS"
        ));
    }
    Ok(Listen { bind, tls })
}

/// Read the chain and the key. A key file that other users can read is refused, as `signing.key` is.
fn load(cert: &Path, key: &Path) -> Result<TlsConfig, String> {
    let chain = std::fs::read(cert).map_err(|e| format!("cannot read {}: {e}", cert.display()))?;
    let mode = std::fs::metadata(key)
        .map_err(|e| format!("cannot read {}: {e}", key.display()))?
        .permissions()
        .mode()
        & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "{} is readable by other users (mode {mode:o}). Make it 0600",
            key.display()
        ));
    }
    let secret = std::fs::read(key).map_err(|e| format!("cannot read {}: {e}", key.display()))?;
    TlsConfig::from_pem(&chain, &secret).map_err(|e| format!("TLS settings refused: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A certificate and key from Platform's own PKI, written as the operator would write them.
    fn files(tag: &str, key_mode: u32) -> (Scratch, PathBuf, PathBuf) {
        let d = std::env::temp_dir().join(format!(
            "platform-listen-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let pki = crate::pki::generate().unwrap();
        let (cert, key) = (d.join("edge.crt"), d.join("edge.key"));
        std::fs::write(&cert, &pki.api.cert_pem).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(key_mode)
            .open(&key)
            .and_then(|mut f| std::io::Write::write_all(&mut f, pki.api.key_pem.as_bytes()))
            .unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(key_mode)).unwrap();
        (Scratch(d), cert, key)
    }

    #[test]
    fn plain_http_is_served_on_loopback() {
        for bind in [None, Some("127.0.0.1:0"), Some("[::1]:0")] {
            let listen = decide(bind, None, None).unwrap();
            assert!(listen.tls.is_none());
            assert_eq!(listen.scheme(), "http");
        }
    }

    #[test]
    fn a_network_bind_without_tls_is_refused() {
        for bind in ["0.0.0.0:0", "[::]:0", "192.0.2.10:443"] {
            let err = decide(Some(bind), None, None).err().unwrap();
            assert!(err.contains("PLATFORM_TLS_CERT"), "{bind}: {err}");
        }
    }

    #[test]
    fn a_network_bind_with_a_certificate_serves_tls() {
        let (_d, cert, key) = files("ok", 0o600);
        for bind in ["0.0.0.0:0", "127.0.0.1:0"] {
            let listen = decide(Some(bind), Some(&cert), Some(&key)).unwrap();
            assert_eq!(listen.scheme(), "https");
        }
    }

    #[test]
    fn half_settings_bad_files_and_an_open_key_are_refused() {
        let (_d, cert, key) = files("bad", 0o600);
        assert!(decide(Some("0.0.0.0:0"), Some(&cert), None).is_err());
        assert!(decide(Some("127.0.0.1:0"), None, Some(&key)).is_err());
        // A key in place of the chain holds no certificate.
        assert!(decide(Some("0.0.0.0:0"), Some(&key), Some(&key)).is_err());
        std::fs::write(&cert, "not a certificate").unwrap();
        assert!(decide(Some("0.0.0.0:0"), Some(&cert), Some(&key)).is_err());
        assert!(decide(Some("not an address"), None, None).is_err());

        let (_e, cert, key) = files("open", 0o644);
        let err = decide(Some("0.0.0.0:0"), Some(&cert), Some(&key))
            .err()
            .unwrap();
        assert!(err.contains("readable by other users"), "{err}");
    }
}
