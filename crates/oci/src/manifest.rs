//! Just enough of the OCI and Docker v2 manifest formats to know a
//! manifest's media type and the digests it names.

use crate::digest::Digest;

pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";

/// Every manifest media type a client may ask for, for an `Accept` header.
pub const ACCEPT_ALL: &str = "application/vnd.oci.image.index.v1+json, \
     application/vnd.oci.image.manifest.v1+json, \
     application/vnd.docker.distribution.manifest.list.v2+json, \
     application/vnd.docker.distribution.manifest.v2+json";

/// A parsed manifest: an index of per-platform manifests, or one image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Manifest {
    Index {
        media_type: String,
        children: Vec<Child>,
    },
    Image {
        media_type: String,
        /// The config blob and every layer.
        blobs: Vec<Digest>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Child {
    pub digest: Digest,
    /// `os/architecture[/variant]`, when the index says.
    pub platform: Option<String>,
    /// For a docker attestation manifest, the platform manifest it describes
    /// (`vnd.docker.reference.digest`). docker's containerd image store
    /// fetches it along with that manifest.
    pub attests: Option<Digest>,
}

impl Manifest {
    pub fn parse(bytes: &[u8]) -> Result<Manifest, String> {
        let v: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| format!("not a manifest: {e}"))?;
        let declared = v
            .get("mediaType")
            .and_then(|m| m.as_str())
            .map(str::to_string);
        let digest_at = |item: &serde_json::Value| -> Result<Digest, String> {
            let s = item
                .get("digest")
                .and_then(|d| d.as_str())
                .ok_or("a descriptor has no digest")?;
            Digest::parse(s).ok_or_else(|| format!("{s} is not a sha256 digest"))
        };
        if let Some(list) = v.get("manifests").and_then(|m| m.as_array()) {
            let children = list
                .iter()
                .map(|item| {
                    let platform = item.get("platform").map(|p| {
                        let field = |k: &str| p.get(k).and_then(|x| x.as_str()).unwrap_or("");
                        let mut s = format!("{}/{}", field("os"), field("architecture"));
                        if !field("variant").is_empty() {
                            s = format!("{s}/{}", field("variant"));
                        }
                        s
                    });
                    let annotation = |k: &str| {
                        item.get("annotations")
                            .and_then(|a| a.get(k))
                            .and_then(|x| x.as_str())
                    };
                    let attests = (annotation("vnd.docker.reference.type")
                        == Some("attestation-manifest"))
                    .then(|| annotation("vnd.docker.reference.digest").and_then(Digest::parse))
                    .flatten();
                    Ok(Child {
                        digest: digest_at(item)?,
                        platform,
                        attests,
                    })
                })
                .collect::<Result<_, String>>()?;
            return Ok(Manifest::Index {
                media_type: declared.unwrap_or_else(|| OCI_INDEX.to_string()),
                children,
            });
        }
        let config = v
            .get("config")
            .ok_or("a manifest has neither manifests nor config")?;
        let mut blobs = vec![digest_at(config)?];
        for layer in v
            .get("layers")
            .and_then(|l| l.as_array())
            .into_iter()
            .flatten()
        {
            blobs.push(digest_at(layer)?);
        }
        Ok(Manifest::Image {
            media_type: declared.unwrap_or_else(|| OCI_MANIFEST.to_string()),
            blobs,
        })
    }

    pub fn media_type(&self) -> &str {
        match self {
            Manifest::Index { media_type, .. } | Manifest::Image { media_type, .. } => media_type,
        }
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// An image manifest naming `config` and `layers`.
    pub fn image(config: &Digest, layers: &[&Digest]) -> Vec<u8> {
        let layers: Vec<_> = layers
            .iter()
            .map(|d| serde_json::json!({"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": d.as_str(), "size": 1}))
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": OCI_MANIFEST,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config.as_str(), "size": 1},
            "layers": layers,
        }))
        .unwrap()
    }

    /// An index naming one child per `(digest, os, arch)`.
    pub fn index(children: &[(&Digest, &str, &str)]) -> Vec<u8> {
        let manifests: Vec<_> = children
            .iter()
            .map(|(d, os, arch)| serde_json::json!({"mediaType": OCI_MANIFEST, "digest": d.as_str(), "size": 1, "platform": {"os": os, "architecture": arch}}))
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": OCI_INDEX,
            "manifests": manifests,
        }))
        .unwrap()
    }

    /// An index naming one platform child and one docker attestation
    /// manifest per `(digest, os, arch, attestation)`.
    pub fn index_with_attestations(children: &[(&Digest, &str, &str, &Digest)]) -> Vec<u8> {
        let manifests: Vec<_> = children
            .iter()
            .flat_map(|(d, os, arch, att)| {
                [
                    serde_json::json!({"mediaType": OCI_MANIFEST, "digest": d.as_str(), "size": 1, "platform": {"os": os, "architecture": arch}}),
                    serde_json::json!({"mediaType": OCI_MANIFEST, "digest": att.as_str(), "size": 1,
                        "platform": {"os": "unknown", "architecture": "unknown"},
                        "annotations": {"vnd.docker.reference.digest": d.as_str(), "vnd.docker.reference.type": "attestation-manifest"}}),
                ]
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": OCI_INDEX,
            "manifests": manifests,
        }))
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn an_index_names_its_children_with_their_platforms() {
        let amd = Digest::of(b"amd");
        let arm = Digest::of(b"arm");
        let m = Manifest::parse(&index(&[
            (&amd, "linux", "amd64"),
            (&arm, "linux", "arm64"),
        ]))
        .unwrap();
        let Manifest::Index {
            children,
            media_type,
        } = m
        else {
            panic!()
        };
        assert_eq!(media_type, OCI_INDEX);
        assert_eq!(children[0].digest, amd);
        assert_eq!(children[1].platform.as_deref(), Some("linux/arm64"));
    }

    #[test]
    fn an_image_names_its_config_and_layers() {
        let (c, l) = (Digest::of(b"c"), Digest::of(b"l"));
        let m = Manifest::parse(&image(&c, &[&l])).unwrap();
        assert_eq!(
            m,
            Manifest::Image {
                media_type: OCI_MANIFEST.into(),
                blobs: vec![c, l]
            }
        );
    }
}
