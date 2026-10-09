//! Image references and digests. A reference must carry a digest. A tag alone names nothing that can be verified,
//! so it is refused here, before any store or registry is touched.

use std::fmt;

use sha2::{Digest as _, Sha256};

/// A `sha256` content digest, the only algorithm accepted.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Digest {
    hex: String,
}

impl Digest {
    /// Parse `sha256:<64 lowercase hex>`.
    pub fn parse(s: &str) -> Result<Digest, RefError> {
        let Some((alg, hex)) = s.split_once(':') else {
            return Err(RefError::BadDigest(s.to_string()));
        };
        if alg != "sha256" {
            return Err(RefError::Algorithm(alg.to_string()));
        }
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(RefError::BadDigest(s.to_string()));
        }
        Ok(Digest {
            hex: hex.to_string(),
        })
    }

    /// The digest of `bytes`.
    pub fn of(bytes: &[u8]) -> Digest {
        Digest::from_hasher(Sha256::new_with_prefix(bytes))
    }

    pub(crate) fn from_hasher(h: Sha256) -> Digest {
        Digest {
            hex: to_hex(&h.finalize()),
        }
    }

    /// The 64 hex characters, without the algorithm.
    pub fn hex(&self) -> &str {
        &self.hex
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sha256:{}", self.hex)
    }
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 15) as usize] as char);
    }
    s
}

/// `[registry/]repository[:tag]@sha256:<hex>`, or a bare `sha256:<hex>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    name: Option<String>,
    tag: Option<String>,
    digest: Digest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefError {
    /// The reference has a name or tag but no digest.
    TagOnly(String),
    /// The digest is not `sha256:` followed by 64 lowercase hex characters.
    BadDigest(String),
    /// A digest algorithm other than sha256.
    Algorithm(String),
    /// The repository name breaks the reference grammar.
    BadName(String),
}

impl fmt::Display for RefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RefError::TagOnly(r) => write!(
                f,
                "image reference {r:?} has no digest; a tag can change under you, so name the image as name@sha256:<digest>"
            ),
            RefError::BadDigest(d) => write!(f, "digest {d:?} is not sha256:<64 lowercase hex>"),
            RefError::Algorithm(a) => write!(f, "digest algorithm {a:?} is not supported; use sha256"),
            RefError::BadName(n) => write!(f, "repository name {n:?} is not a valid image name"),
        }
    }
}

impl std::error::Error for RefError {}

impl ImageRef {
    pub fn parse(s: &str) -> Result<ImageRef, RefError> {
        let s = s.trim();
        let Some((name_part, digest_part)) = s.split_once('@') else {
            if s.starts_with("sha256:") {
                return Ok(ImageRef {
                    name: None,
                    tag: None,
                    digest: Digest::parse(s)?,
                });
            }
            return Err(RefError::TagOnly(s.to_string()));
        };
        let digest = Digest::parse(digest_part)?;
        // A tag is the part after the last ':' that comes after the last '/'. A ':' before that is a registry port.
        let last_slash = name_part.rfind('/').map(|i| i + 1).unwrap_or(0);
        let (name, tag) = match name_part[last_slash..].rfind(':') {
            Some(i) => (
                &name_part[..last_slash + i],
                Some(name_part[last_slash + i + 1..].to_string()),
            ),
            None => (name_part, None),
        };
        if let Some(t) = &tag {
            let ok = !t.is_empty()
                && t.len() <= 128
                && t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
            if !ok {
                return Err(RefError::BadName(name_part.to_string()));
            }
        }
        validate_name(name)?;
        Ok(ImageRef {
            name: Some(name.to_string()),
            tag,
            digest,
        })
    }

    pub fn digest(&self) -> &Digest {
        &self.digest
    }

    /// The tag, kept for display only. It is never used to fetch anything.
    pub fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    /// The registry host, when the first name component is one (it holds a '.' or a ':', or is `localhost`).
    pub fn registry(&self) -> Option<&str> {
        let name = self.name.as_deref()?;
        let (first, _) = name.split_once('/')?;
        (first.contains('.') || first.contains(':') || first == "localhost").then_some(first)
    }

    /// The repository path inside the registry.
    pub fn repository(&self) -> Option<&str> {
        let name = self.name.as_deref()?;
        match self.registry() {
            Some(host) => Some(&name[host.len() + 1..]),
            None => Some(name),
        }
    }
}

fn validate_name(name: &str) -> Result<(), RefError> {
    let bad = || RefError::BadName(name.to_string());
    if name.is_empty() || name.len() > 255 {
        return Err(bad());
    }
    let mut parts = name.split('/').peekable();
    let mut first = true;
    while let Some(part) = parts.next() {
        let is_host = first
            && parts.peek().is_some()
            && (part.contains('.') || part.contains(':') || part == "localhost");
        first = false;
        if is_host {
            let ok = part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b));
            if !ok || part.starts_with(['.', '-', ':']) {
                return Err(bad());
            }
            continue;
        }
        let ok = !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
            && part.starts_with(|c: char| c.is_ascii_alphanumeric())
            && part.ends_with(|c: char| c.is_ascii_alphanumeric());
        if !ok {
            return Err(bad());
        }
    }
    Ok(())
}

impl fmt::Display for ImageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(n) = &self.name {
            write!(f, "{n}")?;
            if let Some(t) = &self.tag {
                write!(f, ":{t}")?;
            }
            write!(f, "@")?;
        }
        write!(f, "{}", self.digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1";

    #[test]
    fn digest_of_known_bytes() {
        // sha256("hello world")
        assert_eq!(
            Digest::of(b"hello world").hex(),
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[test]
    fn registry_port_is_not_a_tag() {
        let r = ImageRef::parse(&format!("127.0.0.1:5000/team/app:v1@sha256:{HEX}")).unwrap();
        assert_eq!(r.registry(), Some("127.0.0.1:5000"));
        assert_eq!(r.repository(), Some("team/app"));
        assert_eq!(r.tag(), Some("v1"));
        let r = ImageRef::parse(&format!("127.0.0.1:5000/app@sha256:{HEX}")).unwrap();
        assert_eq!(r.tag(), None);
        assert_eq!(r.repository(), Some("app"));
    }

    #[test]
    fn uppercase_hex_and_short_digests_are_refused() {
        assert!(matches!(
            Digest::parse(&format!("sha256:{}", HEX.to_uppercase())),
            Err(RefError::BadDigest(_))
        ));
        assert!(matches!(
            Digest::parse("sha256:abc"),
            Err(RefError::BadDigest(_))
        ));
        assert!(matches!(
            Digest::parse(&format!("sha512:{HEX}")),
            Err(RefError::Algorithm(_))
        ));
    }
}
