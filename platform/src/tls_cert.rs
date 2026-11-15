//! Issuing and renewing the edge's TLS certificate (`platform/docs/operator-runbook.md`, "TLS certificate").
//!
//! `superfield-platform cert issue|renew|check` writes `$TLS_CERT` and `$TLS_KEY`, the files the edge reads as
//! `PLATFORM_TLS_CERT` and `PLATFORM_TLS_KEY` (`listen.rs`). The certificate authority is a parameter behind
//! the [`Authority`] trait. The private key is made here and never leaves this process. The authority sees only
//! a certificate signing request, the same shape an ACME order takes.
//!
//! Built: [`FileAuthority`], a local authority held as `ca.crt` and `ca.key` in one directory. It is the test
//! authority and also fits an operator who runs a private authority.
//! Not built: an ACME client. An `https://` authority is refused by name (`authority`), so the trait is the seam
//! a later ACME adapter fills. Nothing here contacts a network.
//!
//! The edge reads its certificate once, at start (`listen.rs`). A renewed file is served after the edge
//! restarts, which `melt deploy` does. Open connections end at that restart. See the runbook for the limit.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rcgen::{
    CertificateParams, CertificateSigningRequestParams, DnType, ExtendedKeyUsagePurpose, Issuer,
    KeyPair,
};
use time::{Duration, OffsetDateTime};

type Result<T> = std::result::Result<T, String>;

/// Lifetime the local authority gives a certificate when the operator names none.
pub const DEFAULT_VALID_DAYS: i64 = 90;
/// `cert renew` renews when fewer than this many days remain, unless told otherwise.
pub const DEFAULT_RENEW_WITHIN_DAYS: i64 = 30;

/// What an authority is asked to sign.
pub struct Request {
    /// The certificate signing request, PEM.
    pub csr_pem: String,
    /// How long the operator asks the certificate to live. An authority may grant less.
    pub valid_for: Duration,
}

/// What an authority returns.
pub struct Issued {
    /// The leaf first, then any intermediates, PEM.
    pub chain_pem: String,
    /// The authority's own certificate, for `$CA_BUNDLE`.
    pub ca_pem: String,
}

/// A certificate authority. An ACME adapter implements this too, behind the same request.
pub trait Authority {
    fn issue(&self, request: &Request) -> Result<Issued>;
}

/// A local authority: `ca.crt` and `ca.key` in one directory.
pub struct FileAuthority {
    ca_pem: String,
    key_pem: String,
}

impl FileAuthority {
    pub fn open(dir: &Path) -> Result<FileAuthority> {
        let read = |name: &str| {
            fs::read_to_string(dir.join(name))
                .map_err(|e| format!("cannot read {}: {e}", dir.join(name).display()))
        };
        Ok(FileAuthority {
            ca_pem: read("ca.crt")?,
            key_pem: read("ca.key")?,
        })
    }

    /// Make a new local authority in `dir` (a test authority, or a private one). The key is owner-only.
    pub fn create(dir: &Path, name: &str) -> Result<()> {
        use rcgen::{BasicConstraints, IsCa, KeyUsagePurpose};
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params.not_before = OffsetDateTime::now_utc() - Duration::hours(1);
        params.not_after = OffsetDateTime::now_utc() + Duration::days(3650);
        let key = KeyPair::generate().map_err(|e| e.to_string())?;
        let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
        write_private(&dir.join("ca.key"), key.serialize_pem().as_bytes())?;
        write_private(&dir.join("ca.crt"), cert.pem().as_bytes())
    }
}

impl Authority for FileAuthority {
    fn issue(&self, request: &Request) -> Result<Issued> {
        let key = KeyPair::from_pem(&self.key_pem).map_err(|e| format!("bad ca.key: {e}"))?;
        let issuer =
            Issuer::from_ca_cert_pem(&self.ca_pem, key).map_err(|e| format!("bad ca.crt: {e}"))?;
        let mut csr = CertificateSigningRequestParams::from_pem(&request.csr_pem)
            .map_err(|e| format!("bad request: {e}"))?;
        let now = OffsetDateTime::now_utc();
        csr.params.not_before = now - Duration::hours(1);
        csr.params.not_after = now + request.valid_for;
        csr.params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let leaf = csr.signed_by(&issuer).map_err(|e| e.to_string())?;
        Ok(Issued {
            chain_pem: format!("{}{}", leaf.pem(), self.ca_pem),
            ca_pem: self.ca_pem.clone(),
        })
    }
}

/// Resolve the `--authority` value. `file:<dir>` or a bare directory is the local authority. An ACME
/// directory URL is refused, because no ACME client is built.
pub fn authority(spec: &str) -> Result<Box<dyn Authority>> {
    if spec.starts_with("https://") || spec.starts_with("http://") {
        return Err(format!(
            "an ACME directory URL ({spec}) is not supported yet: no ACME client is built. Use --authority file:<dir> with ca.crt and ca.key, or implement the `Authority` trait for ACME"
        ));
    }
    let dir = spec.strip_prefix("file:").unwrap_or(spec);
    Ok(Box::new(FileAuthority::open(Path::new(dir))?))
}

/// Write `bytes` to `path` with mode 0600, through a temp file in the same directory and a rename, so a
/// reader sees the old file or the new one and never a partial one. The file is never world-readable, not even
/// for a moment.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = stage(path, bytes)?;
    fs::rename(&tmp, path).map_err(|e| format!("cannot place {}: {e}", path.display()))
}

fn stage(path: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let mut name = path.file_name().ok_or("not a file path")?.to_os_string();
    name.push(format!(".new-{}", std::process::id()));
    let tmp = path.with_file_name(name);
    let _ = fs::remove_file(&tmp);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    Ok(tmp)
}

pub struct Paths<'a> {
    pub cert: &'a Path,
    pub key: &'a Path,
    pub ca_bundle: Option<&'a Path>,
}

/// Make a key, ask the authority to sign it for `name`, and place the files. Both are staged first. A failure
/// before the two renames leaves the old pair untouched.
pub fn issue(
    authority: &dyn Authority,
    name: &str,
    valid_for: Duration,
    paths: &Paths<'_>,
) -> Result<OffsetDateTime> {
    if name.is_empty() || name.contains('/') || name.contains(' ') {
        return Err(format!("{name:?} is not a DNS name or an address"));
    }
    let key = KeyPair::generate().map_err(|e| e.to_string())?;
    let mut params = CertificateParams::new(vec![name.to_string()]).map_err(|e| e.to_string())?;
    params.distinguished_name.push(DnType::CommonName, name);
    let csr = params
        .serialize_request(&key)
        .and_then(|c| c.pem())
        .map_err(|e| e.to_string())?;
    let issued = authority.issue(&Request {
        csr_pem: csr,
        valid_for,
    })?;
    // The authority's answer is checked before it is placed: it must name the host and parse.
    let not_after = expiry_of(issued.chain_pem.as_bytes())?;
    let names = names_of(issued.chain_pem.as_bytes())?;
    if !names.iter().any(|n| n == name) {
        return Err(format!(
            "the authority returned a certificate for {names:?}, not {name}. Nothing was written"
        ));
    }
    let key_tmp = stage(paths.key, key.serialize_pem().as_bytes())?;
    let cert_tmp = stage(paths.cert, issued.chain_pem.as_bytes())?;
    if let Some(bundle) = paths.ca_bundle {
        write_private(bundle, issued.ca_pem.as_bytes())?;
    }
    fs::rename(&key_tmp, paths.key).map_err(|e| format!("cannot place the key: {e}"))?;
    fs::rename(&cert_tmp, paths.cert).map_err(|e| format!("cannot place the certificate: {e}"))?;
    Ok(not_after)
}

/// The not-after instant and the DNS names of the first certificate of a PEM chain.
fn read_leaf(chain_pem: &[u8]) -> Result<(OffsetDateTime, Vec<String>)> {
    use x509_parser::extensions::{GeneralName, ParsedExtension};
    let (_, pem) = x509_parser::pem::parse_x509_pem(chain_pem)
        .map_err(|e| format!("not a PEM certificate: {e}"))?;
    let cert = pem
        .parse_x509()
        .map_err(|e| format!("cannot read the certificate: {e}"))?;
    let not_after = OffsetDateTime::from_unix_timestamp(cert.validity().not_after.timestamp())
        .map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    for ext in cert.extensions() {
        if let ParsedExtension::SubjectAlternativeName(san) = ext.parsed_extension() {
            for n in &san.general_names {
                match n {
                    GeneralName::DNSName(d) => names.push((*d).to_string()),
                    // A host with no DNS name is reached by address, so its certificate names the address.
                    GeneralName::IPAddress(b) => match b.len() {
                        4 => {
                            names.push(std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string())
                        }
                        16 => {
                            let mut o = [0u8; 16];
                            o.copy_from_slice(b);
                            names.push(std::net::Ipv6Addr::from(o).to_string());
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
    }
    Ok((not_after, names))
}

/// The not-after instant of the first certificate of a PEM chain.
pub fn expiry_of(chain_pem: &[u8]) -> Result<OffsetDateTime> {
    Ok(read_leaf(chain_pem)?.0)
}

fn names_of(chain_pem: &[u8]) -> Result<Vec<String>> {
    Ok(read_leaf(chain_pem)?.1)
}

fn days_left(cert: &Path, now: OffsetDateTime) -> Result<i64> {
    let bytes = fs::read(cert).map_err(|e| format!("cannot read {}: {e}", cert.display()))?;
    Ok((expiry_of(&bytes)? - now).whole_days())
}

/// What `renew` did.
#[derive(Debug, PartialEq)]
pub enum Renewal {
    /// More than the window remained. Nothing was written.
    NotDue {
        days_left: i64,
    },
    Renewed {
        not_after: OffsetDateTime,
    },
}

pub fn renew(
    authority: &dyn Authority,
    name: &str,
    valid_for: Duration,
    within_days: i64,
    force: bool,
    paths: &Paths<'_>,
    now: OffsetDateTime,
) -> Result<Renewal> {
    let left = days_left(paths.cert, now)?;
    if !force && left > within_days {
        return Ok(Renewal::NotDue { days_left: left });
    }
    let not_after = issue(authority, name, valid_for, paths)?;
    Ok(Renewal::Renewed { not_after })
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn need<'a>(args: &'a [String], name: &str) -> Result<&'a str> {
    flag(args, name).ok_or_else(|| format!("{name} is required"))
}

fn number(args: &[String], name: &str, default: i64) -> Result<i64> {
    match flag(args, name) {
        None => Ok(default),
        Some(v) => v
            .parse::<i64>()
            .ok()
            .filter(|n| *n >= 0)
            .ok_or_else(|| format!("{name} is not a whole number of days: {v}")),
    }
}

const USAGE: &str = "usage: superfield-platform cert issue|renew --name <dns-name-or-address> --authority file:<dir> --cert <file> --key <file> [--ca-bundle <file>] [--valid-days N]\n       superfield-platform cert renew ... [--within-days N] [--force]\n       superfield-platform cert check --cert <file> [--min-days N]\n       superfield-platform cert init-authority --dir <dir> [--name <text>]";

pub fn run_cli(args: &[String]) -> Result<()> {
    let (cmd, rest) = args.split_first().ok_or(USAGE)?;
    let run = || -> Result<()> {
        match cmd.as_str() {
            "init-authority" => {
                let dir = need(rest, "--dir")?;
                FileAuthority::create(
                    Path::new(dir),
                    flag(rest, "--name").unwrap_or("platform-local-ca"),
                )?;
                println!("authority created in {dir}");
                Ok(())
            }
            "check" => {
                let cert = Path::new(need(rest, "--cert")?);
                let min = number(rest, "--min-days", 0)?;
                let bytes =
                    fs::read(cert).map_err(|e| format!("cannot read {}: {e}", cert.display()))?;
                let not_after = expiry_of(&bytes)?;
                let now = OffsetDateTime::now_utc();
                let left = (not_after - now).whole_days();
                println!("not_after: {not_after}, days_left: {left}");
                // An expired certificate fails even with no minimum.
                if not_after <= now || not_after < now + Duration::days(min) {
                    return Err(format!(
                        "{} expires in {left} days, less than the {min} required (or has expired)",
                        cert.display()
                    ));
                }
                Ok(())
            }
            "issue" | "renew" => {
                let name = need(rest, "--name")?;
                let auth = authority(need(rest, "--authority")?)?;
                let cert = PathBuf::from(need(rest, "--cert")?);
                let key = PathBuf::from(need(rest, "--key")?);
                let bundle = flag(rest, "--ca-bundle").map(PathBuf::from);
                let paths = Paths {
                    cert: &cert,
                    key: &key,
                    ca_bundle: bundle.as_deref(),
                };
                let valid = Duration::days(number(rest, "--valid-days", DEFAULT_VALID_DAYS)?);
                if cmd == "issue" {
                    let not_after = issue(auth.as_ref(), name, valid, &paths)?;
                    println!("issued {name}: not_after: {not_after}");
                } else {
                    let within = number(rest, "--within-days", DEFAULT_RENEW_WITHIN_DAYS)?;
                    let force = rest.iter().any(|a| a == "--force");
                    match renew(
                        auth.as_ref(),
                        name,
                        valid,
                        within,
                        force,
                        &paths,
                        OffsetDateTime::now_utc(),
                    )? {
                        Renewal::NotDue { days_left } => println!(
                            "not due: {days_left} days left, window is {within}. Nothing was written"
                        ),
                        Renewal::Renewed { not_after } => {
                            println!("renewed {name}: not_after: {not_after}")
                        }
                    }
                }
                Ok(())
            }
            _ => Err(USAGE.to_string()),
        }
    };
    run().map_err(|e| format!("cert {cmd} failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let d = std::env::temp_dir().join(format!(
                "tls-cert-{tag}-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&d).unwrap();
            Scratch(d)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn setup(tag: &str) -> (Scratch, FileAuthority) {
        let s = Scratch::new(tag);
        FileAuthority::create(&s.0.join("ca"), "test-ca").unwrap();
        let a = FileAuthority::open(&s.0.join("ca")).unwrap();
        (s, a)
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn issue_writes_owner_only_files_that_the_edge_accepts() {
        let (s, a) = setup("issue");
        let (cert, key) = (s.0.join("edge.crt"), s.0.join("edge.key"));
        let paths = Paths {
            cert: &cert,
            key: &key,
            ca_bundle: None,
        };
        let na = issue(&a, "edge.example.test", Duration::days(10), &paths).unwrap();
        assert_eq!(mode(&cert), 0o600);
        assert_eq!(mode(&key), 0o600);
        // The edge's own loader takes the pair.
        melt_http::TlsConfig::from_pem(&fs::read(&cert).unwrap(), &fs::read(&key).unwrap())
            .unwrap();
        assert_eq!(
            expiry_of(&fs::read(&cert).unwrap()).unwrap().date(),
            na.date()
        );
        assert_eq!(
            names_of(&fs::read(&cert).unwrap()).unwrap(),
            ["edge.example.test"]
        );
    }

    #[test]
    fn renew_replaces_a_certificate_inside_the_window_and_leaves_one_outside() {
        let (s, a) = setup("renew");
        let (cert, key) = (s.0.join("edge.crt"), s.0.join("edge.key"));
        let paths = Paths {
            cert: &cert,
            key: &key,
            ca_bundle: None,
        };
        let first = issue(&a, "edge.example.test", Duration::days(5), &paths).unwrap();
        let now = OffsetDateTime::now_utc();
        // 5 days left, window 30: renew.
        let out = renew(
            &a,
            "edge.example.test",
            Duration::days(90),
            30,
            false,
            &paths,
            now,
        )
        .unwrap();
        let Renewal::Renewed { not_after } = out else {
            panic!("{out:?}")
        };
        assert!(not_after > first + Duration::days(60));
        assert_eq!(mode(&key), 0o600);
        // 90 days left, window 30: nothing written.
        let before = fs::read(&cert).unwrap();
        let out = renew(
            &a,
            "edge.example.test",
            Duration::days(90),
            30,
            false,
            &paths,
            now,
        )
        .unwrap();
        assert!(matches!(out, Renewal::NotDue { .. }));
        assert_eq!(fs::read(&cert).unwrap(), before);
    }

    #[test]
    fn a_certificate_for_another_name_is_not_placed() {
        struct Wrong(FileAuthority);
        impl Authority for Wrong {
            fn issue(&self, r: &Request) -> Result<Issued> {
                // Sign a request for another name.
                let key = KeyPair::generate().unwrap();
                let csr = CertificateParams::new(vec!["other.example.test".into()])
                    .unwrap()
                    .serialize_request(&key)
                    .unwrap()
                    .pem()
                    .unwrap();
                self.0.issue(&Request {
                    csr_pem: csr,
                    valid_for: r.valid_for,
                })
            }
        }
        let (s, a) = setup("wrong");
        let (cert, key) = (s.0.join("edge.crt"), s.0.join("edge.key"));
        let paths = Paths {
            cert: &cert,
            key: &key,
            ca_bundle: None,
        };
        let err = issue(&Wrong(a), "edge.example.test", Duration::days(5), &paths).unwrap_err();
        assert!(err.contains("not edge.example.test"), "{err}");
        assert!(!cert.exists() && !key.exists());
    }

    #[test]
    fn an_acme_url_is_refused_by_name() {
        let err = authority("https://acme.example.test/directory")
            .err()
            .unwrap();
        assert!(err.contains("no ACME client is built"), "{err}");
    }
}
