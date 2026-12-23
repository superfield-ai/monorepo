//! Release artifact manifest, SBOM and verifier (feature
//! `ccsd-m5-reproducible-artifacts`, ADR 0028).
//!
//! A release directory is flat: the ccsd binaries, the `melt` program that also
//! contains them (`melt cred`), one SBOM for each of the two closures and two
//! files this module writes. `MANIFEST` lists `sha256 HEX NAME` for every other file,
//! sorted by name, and names the signer. `MANIFEST.sig` holds the Ed25519
//! signature over the exact `MANIFEST` bytes, as hex. Ed25519 is `ring`, the
//! same library as the receipt verifier (ADR 0021). The SBOM is CycloneDX 1.5
//! JSON written from `Cargo.lock` here: no SBOM tool is in the CI image, and
//! the format is small ("Buy versus build", ADR 0028).
//!
//! `verify` refuses by name, in this order: a wrong signer, a manifest or
//! signature that was changed, a file the manifest lists that is missing, a
//! file whose digest differs, a file the manifest does not list, and a
//! manifest that does not list an SBOM, a ccsd binary or `melt`. Not proven here:
//! trust in the public key. The caller supplies it. Release trust roots, TUF
//! and update distribution are deferred (`ccsd/docs/plan.md`).

use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

pub const MANIFEST: &str = "MANIFEST";
pub const SIGNATURE: &str = "MANIFEST.sig";
pub const SBOM: &str = "ccsd.cdx.json";
const HEADER: &str = "ccsd-release-manifest v1";

/// The binaries of `ccsd-core`; a test keeps this equal to its `[[bin]]` list.
pub const BINARIES: &[&str] = &[
    "ccsd",
    "ccsd-pg-broker",
    "ccsd-monitor",
    "ccsd-proxy",
    "ccsd-provider-broker",
    "ccsd-mcp",
    "ccsd-seal-service",
    "ccsd-ctl",
    "ccsd-approver",
];

/// The `melt` program and the SBOM of its whole closure, CCSD's crates included
/// (ADR 0028, the amendment). `melt` is no `[[bin]]` of `ccsd-core`, so it is
/// not in [`BINARIES`].
pub const MELT_FILES: &[&str] = &["melt", "melt.cdx.json"];

/// Every file a release set holds, by name.
fn required() -> impl Iterator<Item = &'static str> {
    [SBOM]
        .into_iter()
        .chain(BINARIES.iter().copied())
        .chain(MELT_FILES.iter().copied())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
        .collect()
}

/// A new release key: PKCS#8 as hex. Returns the key text and the public key.
pub fn generate_key() -> Result<(String, [u8; 32]), String> {
    let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_| "no CSPRNG for a release key".to_string())?;
    let pair = Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|e| e.to_string())?;
    let mut public = [0u8; 32];
    public.copy_from_slice(pair.public_key().as_ref());
    Ok((hex(doc.as_ref()), public))
}

fn load_key(text: &str) -> Result<Ed25519KeyPair, String> {
    let der = unhex(text.trim()).ok_or("the release key is not hex")?;
    Ed25519KeyPair::from_pkcs8(&der).map_err(|_| "the release key is not an Ed25519 key".into())
}

/// The regular files of a flat directory, name to bytes' digest.
fn digests(dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "a file name is not UTF-8".to_string())?;
        if name == MANIFEST || name == SIGNATURE {
            continue;
        }
        let meta = std::fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err(format!("{name} is not a regular file"));
        }
        out.insert(name, digest_file(&entry.path())?);
    }
    Ok(out)
}

fn digest_file(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(hex(&Sha256::digest(bytes)))
}

/// Reads a seed or key file. Refuses a file that is not a regular file, or that
/// group or other can read or write (review findings L3 and L9). The error
/// names the file and its mode, so a start never panics on a bad file.
pub fn read_secret_file(path: &Path) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    let m = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !m.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let mode = m.permissions().mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "{} is readable or writable by group or other (mode {mode:04o}), it must be 0600",
            path.display()
        ));
    }
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Writes `MANIFEST` and `MANIFEST.sig` for every other file in `dir`.
pub fn sign(dir: &Path, key_text: &str) -> Result<usize, String> {
    let pair = load_key(key_text)?;
    let files = digests(dir)?;
    for need in required() {
        if !files.contains_key(need) {
            return Err(format!(
                "cannot sign: {need} is missing from {}",
                dir.display()
            ));
        }
    }
    write_manifest(dir, &pair, &files)?;
    Ok(files.len())
}

fn write_manifest(
    dir: &Path,
    pair: &Ed25519KeyPair,
    files: &BTreeMap<String, String>,
) -> Result<(), String> {
    let mut text = format!("{HEADER}\nsigner {}\n", hex(pair.public_key().as_ref()));
    for (name, d) in files {
        text.push_str(&format!("sha256 {d} {name}\n"));
    }
    let sig = pair.sign(text.as_bytes());
    std::fs::write(dir.join(MANIFEST), &text).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(SIGNATURE), format!("{}\n", hex(sig.as_ref())))
        .map_err(|e| e.to_string())
}

/// Checks `dir` against `MANIFEST` and `MANIFEST.sig` under the trusted
/// `public_key_hex`. On success returns the number of files verified.
pub fn verify(dir: &Path, public_key_hex: &str) -> Result<usize, String> {
    let trusted = unhex(public_key_hex.trim())
        .filter(|k| k.len() == 32)
        .ok_or("the public key is not 32 bytes of hex")?;
    let text =
        std::fs::read_to_string(dir.join(MANIFEST)).map_err(|e| format!("{MANIFEST}: {e}"))?;
    let sig_text =
        std::fs::read_to_string(dir.join(SIGNATURE)).map_err(|e| format!("{SIGNATURE}: {e}"))?;
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) {
        return Err(format!("{MANIFEST} is modified: wrong header"));
    }
    let signer = lines
        .next()
        .and_then(|l| l.strip_prefix("signer "))
        .and_then(unhex)
        .ok_or_else(|| format!("{MANIFEST} is modified: no signer line"))?;
    if signer != trusted {
        return Err(format!(
            "wrong signer: {MANIFEST} is signed by {}, not the trusted {}",
            hex(&signer),
            hex(&trusted)
        ));
    }
    let sig = unhex(sig_text.trim()).unwrap_or_default();
    UnparsedPublicKey::new(&ED25519, &trusted)
        .verify(text.as_bytes(), &sig)
        .map_err(|_| {
            format!("{MANIFEST} or {SIGNATURE} is modified: the signature does not verify")
        })?;
    let mut listed = BTreeMap::new();
    for l in lines {
        let mut p = l.splitn(3, ' ');
        match (p.next(), p.next(), p.next()) {
            (Some("sha256"), Some(d), Some(n)) if !n.contains('/') => {
                listed.insert(n.to_string(), d.to_string());
            }
            _ => return Err(format!("{MANIFEST} is modified: bad line {l:?}")),
        }
    }
    let actual = digests(dir)?;
    for (name, want) in &listed {
        match actual.get(name) {
            None => return Err(format!("missing file {name}")),
            Some(got) if got != want => {
                return Err(format!(
                    "modified file {name}: sha256 {got}, manifest has {want}"
                ))
            }
            Some(_) => {}
        }
    }
    if let Some(extra) = actual.keys().find(|n| !listed.contains_key(*n)) {
        return Err(format!("unlisted file {extra}: not in {MANIFEST}"));
    }
    for need in required() {
        if !listed.contains_key(need) {
            return Err(format!("{MANIFEST} does not list {need}"));
        }
    }
    Ok(listed.len())
}

/// A CycloneDX 1.5 SBOM from the text of `Cargo.lock`. `only` limits it to
/// the `name version` pairs of a dependency closure (`cargo tree` output), and
/// a pair `Cargo.lock` does not hold is refused by name. `component` is the
/// name and version of the program the SBOM is for, `ccsd` when `None`.
/// Nothing in it varies by time, host or directory.
pub fn sbom(
    lock: &str,
    only: Option<&str>,
    component: Option<(&str, &str)>,
) -> Result<String, String> {
    let (program, program_version) = component.unwrap_or(("ccsd", env!("CARGO_PKG_VERSION")));
    let mut keep: Option<std::collections::BTreeSet<(String, String)>> = only.map(|t| {
        t.lines()
            .filter_map(|l| {
                let mut p = l.split_whitespace();
                Some((
                    p.next()?.to_string(),
                    p.next()?.trim_start_matches('v').to_string(),
                ))
            })
            .collect()
    });
    let mut comps: Vec<serde_json::Value> = Vec::new();
    for block in lock.split("[[package]]").skip(1) {
        let field = |k: &str| {
            block.lines().find_map(|l| {
                l.strip_prefix(k)
                    .and_then(|r| r.strip_prefix(" = \""))
                    .and_then(|r| r.strip_suffix('"'))
            })
        };
        let (Some(name), Some(version)) = (field("name"), field("version")) else {
            return Err("Cargo.lock has a package with no name or version".into());
        };
        if let Some(k) = &mut keep {
            if !k.remove(&(name.to_string(), version.to_string())) {
                continue;
            }
        }
        let mut c = serde_json::json!({
            "type": "library",
            "name": name,
            "version": version,
            "purl": format!("pkg:cargo/{name}@{version}"),
        });
        if let Some(sum) = field("checksum") {
            c["hashes"] = serde_json::json!([{"alg": "SHA-256", "content": sum}]);
        }
        comps.push(c);
    }
    if let Some((name, version)) = keep.iter().flatten().next() {
        return Err(format!("Cargo.lock has no package {name} {version}"));
    }
    if comps.is_empty() {
        return Err("the SBOM would list no component".into());
    }
    let doc = serde_json::json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {"component": {"type": "application", "name": program, "version": program_version}},
        "components": comps,
    });
    serde_json::to_string_pretty(&doc)
        .map(|s| s + "\n")
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(dir: &Path) {
        for b in BINARIES {
            std::fs::write(dir.join(b), format!("binary {b}")).unwrap();
        }
        std::fs::write(dir.join(SBOM), "{}").unwrap();
        std::fs::write(dir.join("melt"), "binary melt").unwrap();
        std::fs::write(dir.join("melt.cdx.json"), "{}").unwrap();
    }

    #[test]
    fn the_binary_list_is_the_cargo_bin_list() {
        let toml = include_str!("../Cargo.toml");
        let mut bins: Vec<&str> = toml
            .split("[[bin]]")
            .skip(1)
            // A [[bin]] with required-features is a test-only fixture. It is
            // never shipped, so it must not be in the release manifest.
            .filter(|b| !b.lines().any(|l| l.starts_with("required-features")))
            .filter_map(|b| b.lines().find_map(|l| l.strip_prefix("name = \"")))
            .filter_map(|l| l.strip_suffix('"'))
            .collect();
        let mut want = BINARIES.to_vec();
        bins.sort();
        want.sort();
        assert_eq!(bins, want);
    }

    #[test]
    fn a_genuine_set_verifies_and_each_defect_is_refused_by_name() {
        let d = tempfile::tempdir().unwrap();
        release(d.path());
        let (key, public) = generate_key().unwrap();
        let (_, other) = generate_key().unwrap();
        sign(d.path(), &key).unwrap();
        let p = hex(&public);
        assert_eq!(verify(d.path(), &p), Ok(BINARIES.len() + 3));
        assert!(verify(d.path(), &hex(&other))
            .unwrap_err()
            .contains("wrong signer"));
        let at = |n: &str| d.path().join(n);
        let flip = |n: &str| {
            let mut b = std::fs::read(at(n)).unwrap();
            b[0] ^= 1;
            std::fs::write(at(n), b).unwrap();
        };
        flip("ccsd-proxy");
        let e = verify(d.path(), &p).unwrap_err();
        assert!(e.contains("modified file ccsd-proxy"), "{e}");
        flip("ccsd-proxy");
        let m = std::fs::read_to_string(at(MANIFEST)).unwrap();
        std::fs::write(at(MANIFEST), m.replace("sha256 ", "sha256 0")).unwrap();
        assert!(verify(d.path(), &p)
            .unwrap_err()
            .contains("MANIFEST or MANIFEST.sig is modified"));
        std::fs::write(at(MANIFEST), &m).unwrap();
        std::fs::remove_file(at("ccsd-mcp")).unwrap();
        assert_eq!(verify(d.path(), &p), Err("missing file ccsd-mcp".into()));
        std::fs::write(at("ccsd-mcp"), "binary ccsd-mcp").unwrap();
        std::fs::write(at("extra"), "x").unwrap();
        assert!(verify(d.path(), &p)
            .unwrap_err()
            .contains("unlisted file extra"));
    }

    #[test]
    fn a_key_file_open_to_group_or_other_is_refused_and_a_0600_one_read() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("k");
        std::fs::write(&f, "abc").unwrap();
        for (mode, ok) in [(0o644, false), (0o660, false), (0o600, true), (0o400, true)] {
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).unwrap();
            let r = read_secret_file(&f);
            assert_eq!(r.is_ok(), ok, "{mode:o}: {r:?}");
            if !ok {
                assert!(r.unwrap_err().contains("0600"));
            }
        }
        assert!(read_secret_file(d.path()).unwrap_err().contains("regular"));
    }

    /// Every name a set needs, written out: `melt`, both SBOM files and the nine.
    fn needed() -> Vec<&'static str> {
        let mut n = BINARIES.to_vec();
        n.extend(["ccsd.cdx.json", "melt", "melt.cdx.json"]);
        n
    }

    #[test]
    fn signing_refuses_a_set_without_a_required_file_by_name() {
        let (key, _) = generate_key().unwrap();
        for name in needed() {
            let d = tempfile::tempdir().unwrap();
            release(d.path());
            std::fs::remove_file(d.path().join(name)).unwrap();
            let e = sign(d.path(), &key).unwrap_err();
            assert!(
                e.starts_with(&format!("cannot sign: {name} is missing from ")),
                "{e}"
            );
        }
    }

    /// The signer refuses such a set, so the manifest is signed here directly.
    #[test]
    fn a_signed_manifest_that_does_not_list_a_required_file_is_refused_by_name() {
        let (key, public) = generate_key().unwrap();
        let pair = load_key(&key).unwrap();
        for name in needed() {
            let d = tempfile::tempdir().unwrap();
            release(d.path());
            std::fs::remove_file(d.path().join(name)).unwrap();
            write_manifest(d.path(), &pair, &digests(d.path()).unwrap()).unwrap();
            assert_eq!(
                verify(d.path(), &hex(&public)),
                Err(format!("MANIFEST does not list {name}"))
            );
        }
    }

    #[test]
    fn the_sbom_is_deterministic_and_limited_to_the_closure() {
        let lock = "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nchecksum = \"ab\"\n\n[[package]]\nname = \"b\"\nversion = \"2.0.0\"\n";
        let all = sbom(lock, None, None).unwrap();
        assert_eq!(all, sbom(lock, None, None).unwrap());
        assert!(all.contains("pkg:cargo/a@1.0.0") && all.contains("pkg:cargo/b@2.0.0"));
        let one = sbom(lock, Some("a v1.0.0\n"), None).unwrap();
        assert!(one.contains("pkg:cargo/a@1.0.0") && !one.contains("pkg:cargo/b@"));
        assert!(sbom(lock, Some("zzz v9\n"), None).is_err());
        assert_eq!(
            sbom(lock, Some("a v1.0.0\nzzz v9\n"), None),
            Err("Cargo.lock has no package zzz 9".into())
        );
    }

    #[test]
    fn the_sbom_names_the_program_it_is_for() {
        let lock = "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"b\"\nversion = \"2.0.0\"\n";
        let make = |c| sbom(lock, Some("b v2.0.0 (/some/dir)\n"), c).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&make(Some(("melt", "0.5.0")))).unwrap();
        assert_eq!(
            doc["metadata"]["component"],
            serde_json::json!({"type": "application", "name": "melt", "version": "0.5.0"})
        );
        let names: Vec<_> = doc["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["b"]);
        assert_eq!(make(Some(("melt", "0.5.0"))), make(Some(("melt", "0.5.0"))));
        let doc: serde_json::Value = serde_json::from_str(&make(None)).unwrap();
        assert_eq!(doc["metadata"]["component"]["name"], "ccsd");
        assert_eq!(
            doc["metadata"]["component"]["version"],
            env!("CARGO_PKG_VERSION")
        );
    }
}
