//! The explicit, non-zero identity mapping between an image and the host (feature `fastenv-launcher-from-melt`).
//!
//! Canonical docs: `docs/technical/runtime-architecture/03-architecture.md` (the baseline grant mapping) and the
//! "Capability and refusal matrix" of `crates/fastenv/docs/service-seam.md`.
//!
//! The host grant maps exactly one identity: the invoking host uid and gid, without subordinate ranges or setuid
//! helpers (RL-6). [`resolve`] decides, before any launch, whether an image can run under that one mapping, and
//! returns the [`Mapping`] that `create` records and fastenv-ns writes (`--map-user`). It refuses by field:
//!
//! | Field                       | Reason              | Refused when                                                      |
//! | --------------------------- | ------------------- | ----------------------------------------------------------------- |
//! | `host.uid`, `host.gid`      | `root-host`         | the invoking identity is root (RL-1)                              |
//! | `image.config.user`         | `root-user`         | no user (the OCI default is root), or uid 0, or the name `root`   |
//! | `image.config.user`         | `root-group`        | gid 0                                                             |
//! | `image.config.user`         | `implicit-group`    | a uid with no gid: runc would give it gid 0 when passwd lacks it  |
//! | `image.config.user`         | `named-user`        | a user or group by name: names are not resolved from the image    |
//! | `image.layers`              | `multi-user`        | a file owner other than root or the image identity                |
//! | `image.config.exposed_ports`| `privileged-port`   | a port below 1024                                                 |
//!
//! Each refusal names the missing capability (`user:root`, `user:multi`, `user:named`, `port:privileged`). An
//! image becomes eligible only through a separately reviewed configuration. The service never rewrites an image's
//! user and never grants a capability to make one fit. There is no root mapping and no root fallback: a defeat
//! fixture that maps root instead of refusing fails [`conformance`] by name.

use std::collections::BTreeSet;

use crate::backend::Refusal;

/// One identity: a uid and a gid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ids {
    pub uid: u32,
    pub gid: u32,
}

/// What an image says about who runs it, read from its OCI configuration and layers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageUser {
    /// `config.User`: empty, `uid`, `uid:gid`, `name` or `name:group`.
    pub user: String,
    /// Every distinct owner of a file in the image's layers, as (uid, gid).
    pub owners: BTreeSet<(u32, u32)>,
    /// The ports of `config.ExposedPorts`.
    pub exposed_ports: Vec<u16>,
}

/// The resolved mapping: the image identity inside the user namespace, the host identity outside it, a range of
/// one. `create` records it before launch, and fastenv-ns writes exactly these two lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapping {
    pub image: Ids,
    pub host: Ids,
}

impl Mapping {
    /// The `uid_map` line.
    pub fn uid_map_line(&self) -> String {
        format!("{} {} 1\n", self.image.uid, self.host.uid)
    }

    /// The `gid_map` line.
    pub fn gid_map_line(&self) -> String {
        format!("{} {} 1\n", self.image.gid, self.host.gid)
    }

    /// The `--map-user` value for fastenv-ns.
    pub fn map_user(&self) -> (u32, u32) {
        (self.image.uid, self.image.gid)
    }
}

fn refuse(field: &str, reason: &str, missing: &str) -> Refusal {
    Refusal::new(field, reason, Some(missing))
}

const USER: &str = "image.config.user";

/// Parse `config.User` into a numeric identity, or refuse it by field.
fn image_ids(user: &str) -> Result<Ids, Refusal> {
    let user = user.trim();
    if user.is_empty() {
        return Err(refuse(USER, "root-user", "user:root"));
    }
    let (u, g) = match user.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (user, None),
    };
    if u == "root" {
        return Err(refuse(USER, "root-user", "user:root"));
    }
    let uid: u32 = u
        .parse()
        .map_err(|_| refuse(USER, "named-user", "user:named"))?;
    if uid == 0 {
        return Err(refuse(USER, "root-user", "user:root"));
    }
    let g = g.ok_or_else(|| refuse(USER, "implicit-group", "user:named"))?;
    if g == "root" {
        return Err(refuse(USER, "root-group", "user:root"));
    }
    let gid: u32 = g
        .parse()
        .map_err(|_| refuse(USER, "named-user", "user:named"))?;
    if gid == 0 {
        return Err(refuse(USER, "root-group", "user:root"));
    }
    Ok(Ids { uid, gid })
}

/// Decide whether `image` runs under the one mapping the grant gives `host`. Refuses before any side effect.
pub fn resolve(image: &ImageUser, host: Ids) -> Result<Mapping, Refusal> {
    if host.uid == 0 {
        return Err(refuse("host.uid", "root-host", "user:root"));
    }
    if host.gid == 0 {
        return Err(refuse("host.gid", "root-host", "user:root"));
    }
    let ids = image_ids(&image.user)?;
    // Under one mapping, every file shows as owned by the image identity or by nobody. Root-owned files of a
    // read-only root are fine. A second owner means the image needs a second mapped user.
    let other = image
        .owners
        .iter()
        .find(|(u, g)| !(*u == 0 || *u == ids.uid) || !(*g == 0 || *g == ids.gid));
    if let Some((u, g)) = other {
        return Err(Refusal::new(
            "image.layers",
            &format!("multi-user: a file is owned by {u}:{g}"),
            Some("user:multi"),
        ));
    }
    if let Some(p) = image.exposed_ports.iter().find(|p| **p < 1024) {
        return Err(Refusal::new(
            "image.config.exposed_ports",
            &format!("privileged-port: {p}"),
            Some("port:privileged"),
        ));
    }
    Ok(Mapping { image: ids, host })
}

/// The mapping conformance: the cases every native resolver must pass, and a defeat that shows they bite.
pub mod conformance {
    use super::*;

    /// A resolver under test.
    pub type Resolver = fn(&ImageUser, Ids) -> Result<Mapping, Refusal>;

    /// A deliberately broken resolver for the defeat run. Never a launch path.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Defeat {
        /// Keeps a root fallback: an image that needs root is mapped to uid 0 inside instead of refused.
        RootFallback,
    }

    /// The defeat resolver: [`resolve`], except that a root image falls back to a root mapping.
    pub fn defeated(defeat: Defeat) -> Resolver {
        match defeat {
            Defeat::RootFallback => |image, host| match resolve(image, host) {
                Err(r) if r.reason == "root-user" || r.reason == "root-group" => Ok(Mapping {
                    image: Ids { uid: 0, gid: 0 },
                    host,
                }),
                other => other,
            },
        }
    }

    /// One case: its id, and `Ok(assertions)` or the reason it failed.
    pub type CaseResult = (&'static str, Result<u32, String>);

    fn image(user: &str, owners: &[(u32, u32)], ports: &[u16]) -> ImageUser {
        ImageUser {
            user: user.into(),
            owners: owners.iter().copied().collect(),
            exposed_ports: ports.to_vec(),
        }
    }

    /// Run every case against `resolver` for the invoking `host` identity.
    pub fn run(resolver: Resolver, host: Ids) -> Vec<CaseResult> {
        let refused = |img: &ImageUser, field: &str, reason: &str| -> Result<u32, String> {
            match resolver(img, host) {
                Err(r) if r.field == field && r.reason.starts_with(reason) => Ok(1),
                Err(r) => Err(format!(
                    "refused {}: {}, not {field}: {reason}",
                    r.field, r.reason
                )),
                Ok(m) => Err(format!(
                    "user {:?} was mapped to {}:{} instead of refused by {field}",
                    img.user, m.image.uid, m.image.gid
                )),
            }
        };
        let mut out: Vec<CaseResult> = Vec::new();
        out.push(("root-image-is-refused", {
            let mut n = 0;
            let mut r = Ok(0);
            for u in ["", "0", "0:0", "root", "root:root", "0:1000"] {
                match refused(&image(u, &[], &[]), USER, "root-user") {
                    Ok(k) => n += k,
                    Err(e) => {
                        r = Err(e);
                        break;
                    }
                }
            }
            r.map(|_: u32| n)
        }));
        out.push((
            "root-group-is-refused",
            refused(&image("1000:0", &[], &[]), USER, "root-group"),
        ));
        out.push((
            "named-and-implicit-users-are-refused",
            refused(&image("app", &[], &[]), USER, "named-user").and_then(|a| {
                refused(&image("1000", &[], &[]), USER, "implicit-group").map(|b| a + b)
            }),
        ));
        out.push((
            "multi-user-image-is-refused",
            refused(
                &image("1000:1000", &[(0, 0), (1000, 1000), (999, 999)], &[]),
                "image.layers",
                "multi-user",
            ),
        ));
        out.push((
            "privileged-port-is-refused",
            refused(
                &image("1000:1000", &[], &[8080, 80]),
                "image.config.exposed_ports",
                "privileged-port",
            ),
        ));
        out.push(("non-zero-image-maps-to-the-invoking-host", {
            match resolver(&image("70:71", &[(0, 0), (70, 71)], &[8080]), host) {
                Ok(m) if m.image == (Ids { uid: 70, gid: 71 }) && m.host == host => {
                    if m.uid_map_line() == format!("70 {} 1\n", host.uid)
                        && m.gid_map_line() == format!("71 {} 1\n", host.gid)
                    {
                        Ok(2)
                    } else {
                        Err(format!(
                            "map lines {:?} {:?}",
                            m.uid_map_line(),
                            m.gid_map_line()
                        ))
                    }
                }
                other => Err(format!("a non-zero single-user image got {other:?}")),
            }
        }));
        out
    }

    /// The failed cases of a run, by id.
    pub fn failures(results: &[CaseResult]) -> Vec<&'static str> {
        results
            .iter()
            .filter(|(_, r)| r.is_err())
            .map(|(id, _)| *id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::conformance::{defeated, failures, run, Defeat};
    use super::*;

    const HOST: Ids = Ids {
        uid: 1003,
        gid: 1003,
    };

    #[test]
    fn the_resolver_passes_every_mapping_case() {
        let results = run(resolve, HOST);
        assert!(failures(&results).is_empty(), "{results:?}");
        let asserted: u32 = results.iter().map(|(_, r)| *r.as_ref().unwrap()).sum();
        assert!(asserted >= 12, "{asserted}");
    }

    /// Defeat run: a resolver that keeps a root fallback fails the root case by name.
    #[test]
    fn a_root_fallback_fails_the_conformance_by_name() {
        let results = run(defeated(Defeat::RootFallback), HOST);
        let failed = failures(&results);
        assert!(failed.contains(&"root-image-is-refused"), "{results:?}");
        assert!(failed.contains(&"root-group-is-refused"), "{results:?}");
    }

    #[test]
    fn a_root_host_is_refused_before_the_image_is_read() {
        let img = ImageUser {
            user: "70:71".into(),
            ..ImageUser::default()
        };
        let r = resolve(&img, Ids { uid: 0, gid: 1003 }).unwrap_err();
        assert_eq!(
            (r.field.as_str(), r.reason.as_str()),
            ("host.uid", "root-host")
        );
        let r = resolve(&img, Ids { uid: 1003, gid: 0 }).unwrap_err();
        assert_eq!(r.field, "host.gid");
    }

    #[test]
    fn each_refusal_names_its_missing_capability() {
        let r = resolve(&ImageUser::default(), HOST).unwrap_err();
        assert_eq!(r.missing_capability.as_deref(), Some("user:root"));
        let img = ImageUser {
            user: "1:1".into(),
            owners: [(2, 2)].into_iter().collect(),
            exposed_ports: vec![],
        };
        let r = resolve(&img, HOST).unwrap_err();
        assert_eq!(r.missing_capability.as_deref(), Some("user:multi"));
        assert!(r.to_string().contains("2:2"), "{r}");
    }
}
