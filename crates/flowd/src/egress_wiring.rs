//! `egress-policy-proxy-wiring`: how `run_step` binds a step to its own
//! policy proxy and to firewall rules for its container.
//!
//! One [`EgressWiring`] lives for the process. It owns the
//! [`PolicyProxies`] set (one listener per distinct policy digest), the
//! docker egress network's gateway and subnet, and the command runner that
//! installs the rendered firewall rules.
//!
//! A step with a self-provisioned grant (`proxy:` unset) is handed the
//! address of the listener for its own policy digest, a container address
//! flowd picked itself (`--ip`), and rules scoped to that address that let
//! it reach only that listener and the controlled DNS. If the rules cannot
//! be installed the step is refused and nothing runs. A grant with an
//! explicit `proxy:` never comes here.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use forge_core::SandboxConfig;
use forge_sandbox::egress::{
    apply_egress_plan, egress_rules, install_egress_rules, CommandRunner, EgressPlan,
    InstalledEgress,
};

use crate::egress_policy::{EgressPolicy, PolicyProxies};
use crate::network::NetworkGrant;

pub struct EgressWiring {
    proxies: PolicyProxies,
    gateway: IpAddr,
    subnet: (Ipv4Addr, u8),
    runner: Arc<dyn CommandRunner>,
    counter: AtomicU32,
}

impl std::fmt::Debug for EgressWiring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressWiring")
            .field("gateway", &self.gateway)
            .field("subnet", &self.subnet)
            .field("policies", &self.proxies.active_digests())
            .finish()
    }
}

/// Parse docker's `a.b.c.d/len` subnet text.
pub fn parse_subnet(text: &str) -> Result<(Ipv4Addr, u8), String> {
    let (ip, len) = text
        .trim()
        .split_once('/')
        .ok_or_else(|| format!("subnet {text:?} has no prefix length"))?;
    let ip: Ipv4Addr = ip
        .parse()
        .map_err(|e| format!("subnet {text:?} is not an IPv4 subnet: {e}"))?;
    let len: u8 = len
        .parse()
        .map_err(|e| format!("subnet {text:?} has a bad prefix length: {e}"))?;
    if !(8..=29).contains(&len) {
        return Err(format!("subnet {text:?} prefix length is out of range"));
    }
    Ok((ip, len))
}

impl EgressWiring {
    pub fn new(
        proxies: PolicyProxies,
        gateway: IpAddr,
        subnet: (Ipv4Addr, u8),
        runner: Arc<dyn CommandRunner>,
    ) -> Self {
        EgressWiring {
            proxies,
            gateway,
            subnet,
            runner,
            counter: AtomicU32::new(0),
        }
    }

    pub fn proxies(&self) -> &PolicyProxies {
        &self.proxies
    }

    /// Make the running listeners match `grants`: called at startup and
    /// each time the grants file is re-read. Returns the digests now live.
    pub fn refresh(&self, grants: &[NetworkGrant]) -> std::io::Result<Vec<String>> {
        self.proxies.sync_from_grants(grants)
    }

    /// Bind `cfg` to the listener of `grant`'s own policy digest.
    pub fn bind(
        &self,
        cfg: SandboxConfig,
        grant: &NetworkGrant,
        egress_network: &str,
    ) -> Result<(SandboxConfig, EgressPlan), String> {
        let digest = EgressPolicy::from_grant(grant).digest();
        let proxy = self.proxies.addr_of(&digest).ok_or_else(|| {
            format!(
                "no egress proxy is running for policy {digest} (egress_enforcement: policy_proxy): the network_grants entry changed \
                 and the listener set was not refreshed"
            )
        })?;
        let plan = EgressPlan {
            policy_digest: digest,
            proxy,
            dns: self.gateway,
        };
        let bound = apply_egress_plan(&cfg, &plan)?;
        if forge_sandbox::effective_network(&bound) != egress_network {
            return Err(format!(
                "the step selects a network other than '{egress_network}', which would route \
                 around the egress rules (egress_enforcement: policy_proxy)"
            ));
        }
        Ok((bound, plan))
    }

    /// An unused-looking container address from the top of the subnet,
    /// where docker's own allocator (which starts low) does not reach.
    /// Distinct for consecutive calls. Docker refuses a clash.
    fn next_source(&self) -> Ipv4Addr {
        let (base, len) = self.subnet;
        let size = 1u32 << (32 - len);
        let mask = !(size - 1);
        let network = u32::from(base) & mask;
        let slots = size / 2;
        loop {
            let n = self.counter.fetch_add(1, Ordering::SeqCst);
            let offset = size - 2 - (n % slots);
            let addr = Ipv4Addr::from(network + offset);
            if IpAddr::V4(addr) != self.gateway {
                return addr;
            }
        }
    }

    /// Pick the container's address, pin it with `--ip`, and install the
    /// rules for it. The returned guard removes them when dropped.
    pub fn install(
        &self,
        plan: &EgressPlan,
        cfg: &mut SandboxConfig,
    ) -> Result<InstalledEgress, String> {
        let rules = egress_rules(plan)?;
        let source = self.next_source();
        let installed =
            install_egress_rules(Arc::clone(&self.runner), &rules, &[IpAddr::V4(source)])?;
        cfg.docker_args.push(format!("--ip={source}"));
        Ok(installed)
    }
}
