//! The bridge network: one Linux bridge per runtime root, a veth pair for each container on it, and a policy per
//! container (docs/design/runtime.md, "Bridge network").
//!
//! The bridge has no address and no gateway. The host has no route into the subnet, and a container has no route
//! out. Two containers talk only when one names the other in `peers`, and then both ways, because a connection needs
//! both directions. A container resolves a peer by name only when the pair is linked. The policy is an nftables
//! bridge-family chain that drops every frame on this bridge that no link allows. It never touches another bridge.
//!
//! The `ip`, `nsenter`, and `nft` programs of the host do the kernel work. The kernel is the substrate, and these are
//! its own tools. Nothing here keeps state the kernel does not hold, except one lease file per container.

use std::fs;
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::error::{Error, Result};

/// Held across a bridged launch, from the first lease to the policy write, and across a bridged cleanup. Two
/// launches must not pick one address, and a cleanup must not write a policy that a launch is still building.
static NET_LOCK: Mutex<()> = Mutex::new(());

/// The lease file in a container's directory. It names the address, the name, and the peers of the container.
const LEASE: &str = "net.json";

pub(crate) fn lock() -> MutexGuard<'static, ()> {
    NET_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// What one container holds on the bridge. Its MAC and its veth names derive from its id, so the lease needs none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Lease {
    pub name: String,
    pub address: Ipv4Addr,
    pub peers: Vec<String>,
    /// The order in which leases were taken on this bridge, one more than the highest held. A lease from before the
    /// field existed reads as 0, the oldest.
    #[serde(default)]
    pub serial: u64,
    /// Set just before the container is stopped, after its replacement is healthy. A retiring container keeps its
    /// links, so the requests it holds finish, but its name resolves to the replacement.
    #[serde(default)]
    pub retiring: bool,
}

/// The serial of a lease taken now.
pub(crate) fn next_serial(taken: &[(String, Lease)]) -> u64 {
    taken.iter().map(|(_, l)| l.serial + 1).max().unwrap_or(0)
}

/// The names of one runtime root's bridge, table, and subnet. A hash of the containers directory picks them, so two
/// roots on one host never share a bridge or a table.
pub(crate) struct Bridge {
    pub name: String,
    pub table: String,
    /// The second and third octets of `10.a.b.0/24`.
    octets: [u8; 2],
}

fn digest(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn bridge(containers: &Path) -> Bridge {
    let h = digest(&[containers.as_os_str().as_encoded_bytes()]);
    Bridge {
        name: format!("mlt{}", hex(&h[..4])),
        table: format!("mlt_{}", hex(&h[..4])),
        octets: [h[4], h[5]],
    }
}

/// The host-side veth and the peer that moves into the container. Both are 14 characters or fewer.
fn veth_names(id: &str) -> (String, String) {
    let h = digest(&[id.as_bytes()]);
    (format!("vh{}", hex(&h[..6])), format!("vp{}", hex(&h[..6])))
}

/// A locally administered unicast MAC, so it never collides with a vendor's address.
fn mac(id: &str) -> [u8; 6] {
    let h = digest(&[id.as_bytes()]);
    [0x02, h[6], h[7], h[8], h[9], h[10]]
}

/// Every lease under `containers`, by container id.
pub(crate) fn leases(containers: &Path) -> Result<Vec<(String, Lease)>> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(containers) else {
        return Ok(out);
    };
    for e in entries {
        let e = e?;
        let path = e.path().join(LEASE);
        if !path.is_file() {
            continue;
        }
        let lease: Lease = serde_json::from_slice(&fs::read(&path)?)
            .map_err(|e| Error::Host(format!("{} is not a lease: {e}", path.display())))?;
        out.push((e.file_name().to_string_lossy().into_owned(), lease));
    }
    Ok(out)
}

/// The address a bridged container holds, read from its lease. None for a container with no lease.
pub(crate) fn address_of(dir: &Path) -> Option<Ipv4Addr> {
    let bytes = fs::read(dir.join(LEASE)).ok()?;
    serde_json::from_slice::<Lease>(&bytes)
        .ok()
        .map(|l| l.address)
}

/// The lowest host address in the subnet that no lease holds. Hosts .0, .1 and .255 are never handed out.
pub(crate) fn allocate(bridge: &Bridge, taken: &[(String, Lease)]) -> Result<Ipv4Addr> {
    let [a, b] = bridge.octets;
    for host in 2..=254u8 {
        let candidate = Ipv4Addr::new(10, a, b, host);
        if !taken.iter().any(|(_, l)| l.address == candidate) {
            return Ok(candidate);
        }
    }
    Err(Error::Host(format!(
        "bridge {} has no free address: 253 containers hold one",
        bridge.name
    )))
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::Host(format!("cannot run {program} ({e})")))?;
    if !out.status.success() {
        return Err(Error::Host(format!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn set_sysctl(path: &str, value: &str) -> Result<()> {
    fs::write(path, value).map_err(|e| Error::Host(format!("cannot write {path} ({e})")))
}

/// Create the bridge if it is absent. It gets no address, and no IPv6 link-local address, which would give the host
/// a way into the bridge. IPv6 is off on it before it comes up.
pub(crate) fn ensure_bridge(bridge: &Bridge) -> Result<()> {
    if run("ip", &["-o", "link", "show", "dev", &bridge.name]).is_ok() {
        return Ok(());
    }
    run("ip", &["link", "add", &bridge.name, "type", "bridge"])?;
    set_sysctl(
        &format!("/proc/sys/net/ipv6/conf/{}/disable_ipv6", bridge.name),
        "1",
    )?;
    run("ip", &["link", "set", &bridge.name, "up"])?;
    Ok(())
}

/// Give a freshly cloned container its interface. The child waits on its sync pipe while this runs, so the first
/// process sees `eth0` already configured. `pid` is that child, in its new network namespace.
pub(crate) fn attach(bridge: &Bridge, id: &str, pid: i32, address: Ipv4Addr) -> Result<()> {
    let (host, peer) = veth_names(id);
    let pid_s = pid.to_string();
    let mac_s = hex_mac(mac(id));
    let addr_s = format!("{address}/24");
    let setup = || -> Result<()> {
        run(
            "ip",
            &["link", "add", &host, "type", "veth", "peer", "name", &peer],
        )?;
        set_sysctl(&format!("/proc/sys/net/ipv6/conf/{host}/disable_ipv6"), "1")?;
        run("ip", &["link", "set", &host, "master", &bridge.name])?;
        run("ip", &["link", "set", &host, "up"])?;
        run("ip", &["link", "set", &peer, "netns", &pid_s])?;
        run(
            "nsenter",
            &[
                "-t", &pid_s, "-n", "ip", "link", "set", &peer, "name", "eth0", "address", &mac_s,
            ],
        )?;
        run(
            "nsenter",
            &[
                "-t", &pid_s, "-n", "ip", "addr", "add", &addr_s, "dev", "eth0",
            ],
        )?;
        run(
            "nsenter",
            &["-t", &pid_s, "-n", "ip", "link", "set", "eth0", "up"],
        )?;
        Ok(())
    };
    setup().inspect_err(|_| {
        let _ = run("ip", &["link", "del", &host]);
    })
}

fn hex_mac(m: [u8; 6]) -> String {
    m.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Two containers are linked when either names the other. The pair is then allowed both ways.
fn linked(a: &(String, Lease), b: &(String, Lease)) -> bool {
    a.1.peers.contains(&b.1.name) || b.1.peers.contains(&a.1.name)
}

/// The nftables script for this bridge: an allow rule for each linked ordered pair, ARP for resolution, and a drop
/// for every other frame that enters the bridge. The chain's policy is accept, so other bridges are untouched.
pub(crate) fn policy(bridge: &Bridge, all: &[(String, Lease)]) -> String {
    let mut s = format!(
        "add table bridge {t}\ndelete table bridge {t}\ntable bridge {t} {{\n  chain forward {{\n    type filter hook forward priority 0; policy accept;\n    meta ibrname \"{b}\" ether type arp accept\n",
        t = bridge.table,
        b = bridge.name
    );
    for (i, a) in all.iter().enumerate() {
        for (j, b) in all.iter().enumerate() {
            if i != j && linked(a, b) {
                s.push_str(&format!(
                    "    meta ibrname \"{}\" ether saddr {} ether daddr {} accept\n",
                    bridge.name,
                    hex_mac(mac(&a.0)),
                    hex_mac(mac(&b.0))
                ));
            }
        }
    }
    s.push_str(&format!(
        "    meta ibrname \"{}\" drop\n  }}\n}}\n",
        bridge.name
    ));
    s
}

/// The hosts file for one container: its own name, and each peer it is linked to, one address per name.
///
/// While a service is replaced, two containers hold its name. The name resolves to the one that is not retiring,
/// and of those to the oldest, so a replacement that is still starting gets no traffic. Once it is healthy the old
/// one is marked retiring and the name moves to the replacement before the old one is stopped
/// (docs/design/runtime.md, "Bridge network").
pub(crate) fn hosts(all: &[(String, Lease)], me: usize) -> String {
    let mut s = String::from("127.0.0.1 localhost\n::1 localhost ip6-localhost ip6-loopback\n");
    s.push_str(&format!("{} {}\n", all[me].1.address, all[me].1.name));
    let mut chosen: std::collections::BTreeMap<&str, &Lease> = std::collections::BTreeMap::new();
    for (j, other) in all.iter().enumerate() {
        if j == me || other.1.name == all[me].1.name || !linked(&all[me], other) {
            continue;
        }
        let rank = |l: &Lease| (l.retiring, l.serial);
        chosen
            .entry(other.1.name.as_str())
            .and_modify(|held| {
                if rank(&other.1) < rank(held) {
                    *held = &other.1;
                }
            })
            .or_insert(&other.1);
    }
    for (name, lease) in chosen {
        s.push_str(&format!("{} {name}\n", lease.address));
    }
    s
}

/// Mark the container in `dir` as retiring and rewrite every hosts file, so its name resolves to its replacement.
/// A container with no lease is not bridged, and nothing changes. The caller holds [`lock`].
pub(crate) fn retire(bridge: &Bridge, containers: &Path, dir: &Path) -> Result<()> {
    let Ok(bytes) = fs::read(dir.join(LEASE)) else {
        return Ok(());
    };
    let mut lease: Lease = serde_json::from_slice(&bytes)
        .map_err(|e| Error::Host(format!("{} is not a lease: {e}", dir.display())))?;
    lease.retiring = true;
    write_lease(dir, &lease)?;
    sync(bridge, containers)
}

/// Write the lease of a container that is about to start. The caller holds [`lock`].
pub(crate) fn write_lease(dir: &Path, lease: &Lease) -> Result<()> {
    fs::write(dir.join(LEASE), serde_json::to_vec(lease).unwrap())?;
    Ok(())
}

/// Bring the host's policy and every container's hosts file up to date with the leases on disk. Called after a
/// bridged container joins and after one leaves. The caller holds [`lock`].
pub(crate) fn sync(bridge: &Bridge, containers: &Path) -> Result<()> {
    let all = leases(containers)?;
    let script = policy(bridge, &all);
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Host(format!("cannot run nft ({e})")))?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(script.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(Error::Host(format!(
            "nft refused the bridge policy: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    for (i, (id, _)) in all.iter().enumerate() {
        let upper = containers.join(id).join("upper");
        if !upper.is_dir() {
            continue;
        }
        let etc = upper.join("etc");
        fs::create_dir_all(&etc)?;
        let tmp = etc.join("hosts.tmp");
        fs::write(&tmp, hosts(&all, i))?;
        fs::rename(&tmp, etc.join("hosts"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(name: &str, host: u8, peers: &[&str]) -> (String, Lease) {
        (
            format!("{name}-id"),
            Lease {
                name: name.into(),
                address: Ipv4Addr::new(10, 7, 9, host),
                peers: peers.iter().map(|p| p.to_string()).collect(),
                serial: host as u64,
                retiring: false,
            },
        )
    }

    #[test]
    fn names_stay_within_the_kernel_limit_and_differ_per_root() {
        let a = bridge(Path::new("/x/one/containers"));
        let b = bridge(Path::new("/x/two/containers"));
        assert!(a.name.len() <= 15 && a.table.len() <= 15);
        assert_ne!(a.name, b.name);
        let (host, peer) = veth_names("app-1");
        assert!(host.len() <= 15 && peer.len() <= 15);
        assert_ne!(host, peer);
    }

    #[test]
    fn macs_are_local_unicast_and_per_container() {
        let m = mac("app-1");
        assert_eq!(m[0] & 0x03, 0x02, "locally administered and unicast");
        assert_ne!(mac("app-1"), mac("db-1"));
    }

    #[test]
    fn the_first_free_address_skips_held_ones() {
        let br = Bridge {
            name: "mlt".into(),
            table: "mlt_".into(),
            octets: [7, 9],
        };
        assert_eq!(allocate(&br, &[]).unwrap(), Ipv4Addr::new(10, 7, 9, 2));
        let taken = vec![lease("db", 2, &[]), lease("app", 3, &[])];
        assert_eq!(allocate(&br, &taken).unwrap(), Ipv4Addr::new(10, 7, 9, 4));
    }

    #[test]
    fn a_full_subnet_is_refused_by_name() {
        let br = Bridge {
            name: "mlt".into(),
            table: "mlt_".into(),
            octets: [7, 9],
        };
        let taken: Vec<_> = (2..=254u8)
            .map(|h| lease(&format!("c{h}"), h, &[]))
            .collect();
        let err = allocate(&br, &taken).unwrap_err().to_string();
        assert!(err.contains("no free address"), "{err}");
    }

    #[test]
    fn only_a_named_pair_is_allowed_and_only_in_both_directions() {
        let br = Bridge {
            name: "mlt".into(),
            table: "mlt_t".into(),
            octets: [7, 9],
        };
        // app names db. db names nobody. stranger names nobody and is named by nobody.
        let all = vec![
            lease("app", 2, &["db"]),
            lease("db", 3, &[]),
            lease("stranger", 4, &[]),
        ];
        let script = policy(&br, &all);
        let app = hex_mac(mac("app-id"));
        let db = hex_mac(mac("db-id"));
        let stranger = hex_mac(mac("stranger-id"));
        assert!(script.contains(&format!("ether saddr {app} ether daddr {db} accept")));
        assert!(script.contains(&format!("ether saddr {db} ether daddr {app} accept")));
        assert!(!script.contains(&format!("ether daddr {stranger} accept")));
        assert!(!script.contains(&format!("ether saddr {stranger} ether daddr")));
        assert!(script.contains("ether type arp accept"));
        assert!(script
            .trim_end()
            .ends_with("meta ibrname \"mlt\" drop\n  }\n}"));
        assert!(script.starts_with("add table bridge mlt_t\ndelete table bridge mlt_t\n"));
    }

    #[test]
    fn a_container_resolves_only_the_peers_it_is_linked_to() {
        let all = vec![
            lease("app", 2, &["db"]),
            lease("db", 3, &[]),
            lease("stranger", 4, &[]),
        ];
        let app = hosts(&all, 0);
        assert!(app.contains("10.7.9.2 app\n"));
        assert!(app.contains("10.7.9.3 db\n"));
        assert!(!app.contains("stranger"));
        let db = hosts(&all, 1);
        assert!(db.contains("10.7.9.2 app\n"), "a link is two ways");
        assert!(!db.contains("stranger"));
    }

    #[test]
    fn a_replaced_name_resolves_to_the_old_container_until_it_retires_then_to_the_new_one() {
        // db is replaced: the old one (serial 3) serves, the new one (serial 5) is starting.
        let mut all = vec![
            lease("app", 2, &["db"]),
            lease("db", 3, &[]),
            lease("db", 5, &[]),
        ];
        all[2].0 = "db-new-id".into();
        let app = hosts(&all, 0);
        assert!(app.contains("10.7.9.3 db\n"), "{app}");
        assert!(
            !app.contains("10.7.9.5"),
            "a starting replacement gets no traffic: {app}"
        );
        // Listed the other way round, the same name still resolves to the oldest.
        let mut flipped = all.clone();
        flipped.swap(1, 2);
        assert!(hosts(&flipped, 0).contains("10.7.9.3 db\n"));
        // The replacement is healthy: the old one retires, and the name moves before it stops.
        all[1].1.retiring = true;
        let app = hosts(&all, 0);
        assert!(app.contains("10.7.9.5 db\n"), "{app}");
        assert!(!app.contains("10.7.9.3"), "{app}");
        // The retiring container keeps its links, so the requests it holds can finish.
        let br = Bridge {
            name: "mlt".into(),
            table: "mlt_t".into(),
            octets: [7, 9],
        };
        let script = policy(&br, &all);
        let (a, old) = (hex_mac(mac("app-id")), hex_mac(mac("db-id")));
        assert!(script.contains(&format!("ether saddr {a} ether daddr {old} accept")));
        // Each copy of db names itself, never the other copy.
        assert!(hosts(&all, 2).contains("10.7.9.5 db\n"));
        assert!(!hosts(&all, 2).contains("10.7.9.3"));
    }

    #[test]
    fn a_lease_from_before_serials_reads_as_the_oldest_and_the_next_serial_is_one_more() {
        let old: Lease =
            serde_json::from_str(r#"{"name":"db","address":"10.7.9.3","peers":[]}"#).unwrap();
        assert_eq!((old.serial, old.retiring), (0, false));
        assert_eq!(next_serial(&[]), 0);
        assert_eq!(next_serial(&[lease("a", 2, &[]), lease("b", 7, &[])]), 8);
    }
}
