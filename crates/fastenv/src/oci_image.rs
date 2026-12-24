// oci_image.rs — the three OCI image documents, as far as fastenv and melt-runtime read them.
//
// Canonical docs: melt/docs/design/runtime.md ("Crates bought, not built"),
// melt/docs/decisions.md (2026-12-17, "cut oci-spec"),
// docs/engineering-strategy.md section 3 ("Buy versus build").
//
// The image index, the image manifest and the image configuration, in both the
// OCI and the Docker v2 form. Each struct holds only the fields a caller reads.
// serde_json does the parsing. Every other field is accepted and ignored. A
// read field that is missing, of the wrong type or repeated refuses the whole
// document, so nothing it names is ever fetched.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer};

/// A content digest, `algorithm:value`, checked against the OCI descriptor
/// grammar when it is made. A sha256, sha384 or sha512 value is lowercase hex
/// of the algorithm's length. Another well-formed algorithm parses, so an index
/// entry nobody chooses does not refuse the index. A caller that puts a digest
/// in a path or a request checks for sha256 itself.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct Digest(String);

/// Why a text is not a digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DigestError(String);

impl fmt::Display for DigestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not a digest", self.0)
    }
}

impl std::error::Error for DigestError {}

impl Digest {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for Digest {
    type Error = DigestError;

    fn try_from(text: String) -> Result<Digest, DigestError> {
        let well_formed = text.split_once(':').is_some_and(|(algorithm, value)| {
            let algorithm_ok = algorithm.split(['+', '.', '_', '-']).all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            });
            let value_ok = !value.is_empty()
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'=' | b'_' | b'-'));
            let hex_len = match algorithm {
                "sha256" => Some(64),
                "sha384" => Some(96),
                "sha512" => Some(128),
                _ => None,
            };
            let hex_ok = hex_len.is_none_or(|len| {
                value.len() == len
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            });
            algorithm_ok && value_ok && hex_ok
        });
        if well_formed {
            Ok(Digest(text))
        } else {
            Err(DigestError(text))
        }
    }
}

impl FromStr for Digest {
    type Err = DigestError;

    fn from_str(text: &str) -> Result<Digest, DigestError> {
        Digest::try_from(text.to_owned())
    }
}

/// The platform of an index entry, spelled as the document spells it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Platform {
    pub architecture: String,
    pub os: String,
}

/// A pointer to one blob or one manifest.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub media_type: String,
    pub digest: Digest,
    pub size: u64,
    pub platform: Option<Platform>,
}

/// An image index, or a Docker manifest list.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageIndex {
    pub schema_version: u32,
    pub media_type: Option<String>,
    pub manifests: Vec<Descriptor>,
}

/// An image manifest.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageManifest {
    pub schema_version: u32,
    pub media_type: Option<String>,
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
}

/// An image configuration.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ImageConfiguration {
    pub architecture: String,
    pub os: String,
    pub rootfs: RootFs,
    pub config: Option<Config>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RootFs {
    #[serde(rename = "type")]
    pub kind: String,
    pub diff_ids: Vec<String>,
}

/// The `config` object of an image configuration: how to run the image. A
/// field that is null or absent is unset.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Config {
    pub user: Option<String>,
    pub env: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub working_dir: Option<String>,
    /// The paths of the `Volumes` object, sorted.
    #[serde(default, deserialize_with = "keys_of_an_object")]
    pub volumes: Option<Vec<String>>,
    /// The signal that asks the image's process to stop, as `docker stop`
    /// reads it: a name such as `SIGINT`.
    pub stop_signal: Option<String>,
}

/// `Volumes` is Go's `map[string]struct{}`: an object whose values are objects.
fn keys_of_an_object<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    #[derive(Deserialize)]
    struct EmptyObject {}

    let map = Option::<BTreeMap<String, EmptyObject>>::deserialize(deserializer)?;
    Ok(map.map(|m| m.into_keys().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX64: &str = "6c3c624b58dbbcd3c0dd82b4c53f04194d1247c6eebdaab7c610cf7d66709b3b";

    #[test]
    fn a_malformed_digest_is_refused() {
        let upper = format!("sha256:{}", HEX64.to_uppercase());
        let newline = format!("sha256:{HEX64}\n");
        let space = format!(" sha256:{HEX64}");
        let second_colon = format!("sha256:{HEX64}:a");
        let not_hex = format!("sha256:{}z", &HEX64[1..]);
        let sha384 = format!("sha384:{HEX64}");
        let sha512 = format!("sha512:{HEX64}");
        let refused = [
            // oci-spec 0.10.0's own invalid cases.
            "",
            "foo",
            ":",
            "blah+",
            "_digest:somevalue",
            ":blah",
            "blah:",
            "FooBar:123abc",
            "^:foo",
            "bar^baz:blah",
            "sha256:123456*78",
            "sha256:6c3c624b58dbbcd3c0dd82b4z53f04194d1247c6eebdaab7c610cf7d66709b3b",
            "sha384:x",
            &sha384,
            &sha512,
            &upper,
            &newline,
            &space,
            &second_colon,
            &not_hex,
            "sha256:../../etc",
            "sha256:a/b",
            "sha256:a b",
            "foo:a/b",
            "foo:a\\b",
            "foo:a b",
            "foo:a\nb",
            "foo:a:b",
        ];
        for text in refused {
            assert!(text.parse::<Digest>().is_err(), "parsed: {text:?}");
        }
    }

    #[test]
    fn a_well_formed_digest_is_accepted() {
        let sha256 = format!("sha256:{HEX64}");
        let sha384 = format!("sha384:{}{}", HEX64, &HEX64[..32]);
        let sha512 = format!("sha512:{HEX64}{HEX64}");
        for text in [
            sha256.as_str(),
            &sha384,
            &sha512,
            "foo:bar",
            "xxhash:42",
            "multihash+base58:QmRZxt2b1FVZPNqd8hsiykDL3TdBDeTSPX9Kv46HmX4Gx8",
            "a.b_c-d:A=_-",
        ] {
            let digest: Digest = text.parse().unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(digest.as_str(), text);
            assert_eq!(digest.to_string(), text);
        }
    }
}
