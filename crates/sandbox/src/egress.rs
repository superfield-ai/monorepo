//! `egress-policy-proxy`: how a container is bound to its own policy proxy.
//!
//! A container gets exactly one way out: the TCP port of the proxy that was
//! started for its egress policy digest, plus the controlled DNS server.
//! Every other IPv4 and IPv6 destination is dropped. The rules here are data
//! (`Rule`) so they can be rendered for `iptables`/`ip6tables` and also
//! evaluated in tests without touching any real network.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use forge_core::SandboxConfig;

use crate::effective_network;

/// Label carrying the policy digest on the container.
pub const EGRESS_POLICY_LABEL: &str = "forge.egress-policy";

/// What one container is allowed to reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressPlan {
    /// Digest of the egress policy; names the proxy listener.
    pub policy_digest: String,
    /// The dedicated proxy listener for that digest.
    pub proxy: SocketAddr,
    /// The controlled DNS server, reached on port 53.
    pub dns: IpAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    V4,
    V6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Accept,
    Drop,
}

/// One ordered egress rule. `dest` of `None` matches every destination of
/// the family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub family: Family,
    pub proto: Option<Proto>,
    pub dest: Option<(IpAddr, u16)>,
    pub verdict: Verdict,
}

fn family_of(ip: &IpAddr) -> Family {
    match ip {
        IpAddr::V4(_) => Family::V4,
        IpAddr::V6(_) => Family::V6,
    }
}

/// The ordered rule list: accept the proxy, accept DNS, drop everything
/// else on both families.
pub fn egress_rules(plan: &EgressPlan) -> Result<Vec<Rule>, String> {
    if plan.policy_digest.is_empty() {
        return Err("an egress plan needs a policy digest".into());
    }
    for ip in [plan.proxy.ip(), plan.dns] {
        if ip.is_unspecified() || ip.is_multicast() {
            return Err(format!("egress plan address {ip} is not a usable host"));
        }
    }
    if plan.proxy.port() == 0 {
        return Err("egress plan proxy port is 0".into());
    }
    let mut rules = vec![Rule {
        family: family_of(&plan.proxy.ip()),
        proto: Some(Proto::Tcp),
        dest: Some((plan.proxy.ip(), plan.proxy.port())),
        verdict: Verdict::Accept,
    }];
    for proto in [Proto::Udp, Proto::Tcp] {
        rules.push(Rule {
            family: family_of(&plan.dns),
            proto: Some(proto),
            dest: Some((plan.dns, 53)),
            verdict: Verdict::Accept,
        });
    }
    for family in [Family::V4, Family::V6] {
        rules.push(Rule {
            family,
            proto: None,
            dest: None,
            verdict: Verdict::Drop,
        });
    }
    Ok(rules)
}

/// First-match evaluation of `rules`; no match means drop.
pub fn evaluate(rules: &[Rule], dest: IpAddr, port: u16, proto: Proto) -> Verdict {
    let family = family_of(&dest);
    for r in rules {
        if r.family != family {
            continue;
        }
        if r.proto.is_some_and(|p| p != proto) {
            continue;
        }
        if r.dest.is_some_and(|d| d != (dest, port)) {
            continue;
        }
        return r.verdict;
    }
    Verdict::Drop
}

/// Render `rules` as argument lines for `iptables` (V4) or `ip6tables` (V6),
/// scoped to one container source address and appended to `chain`.
pub fn render_iptables(rules: &[Rule], family: Family, chain: &str, source: IpAddr) -> Vec<String> {
    rules
        .iter()
        .filter(|r| r.family == family)
        .map(|r| {
            let mut line = format!("-A {chain} -s {source}");
            if let Some(p) = r.proto {
                line.push_str(match p {
                    Proto::Tcp => " -p tcp",
                    Proto::Udp => " -p udp",
                });
            }
            if let Some((ip, port)) = r.dest {
                line.push_str(&format!(" -d {ip} --dport {port}"));
            }
            line.push_str(match r.verdict {
                Verdict::Accept => " -j ACCEPT",
                Verdict::Drop => " -j DROP",
            });
            line
        })
        .collect()
}

/// Bind `config` to `plan`: a named user-defined network, the controlled
/// DNS, the proxy environment and the digest label. Refuses configs that
/// could route around the proxy.
pub fn apply_egress_plan(
    config: &SandboxConfig,
    plan: &EgressPlan,
) -> Result<SandboxConfig, String> {
    egress_rules(plan)?;
    let network = effective_network(config);
    if matches!(
        network.as_str(),
        "none" | "host" | "bridge" | "default" | ""
    ) {
        return Err(format!(
            "network {network:?} cannot carry an egress policy proxy: use a user-defined network"
        ));
    }
    if network.starts_with("container:") {
        return Err("a container: network shares another container's egress".into());
    }
    for a in &config.docker_args {
        let flag = a.split('=').next().unwrap_or(a);
        if matches!(
            flag,
            "--dns"
                | "--dns-option"
                | "--dns-search"
                | "--add-host"
                | "--link"
                | "--privileged"
                | "--ip"
                | "--ip6"
        ) || a.starts_with("--cap-add")
        {
            return Err(format!("{flag} would bypass the controlled egress path"));
        }
    }
    let proxy_url = format!("http://{}", plan.proxy);
    let mut out = config.clone();
    out.env.retain(|e| {
        !matches!(
            e.to_ascii_uppercase().as_str(),
            "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY"
        )
    });
    out.docker_args.push(format!("--dns={}", plan.dns));
    out.docker_args.push("--label".into());
    out.docker_args
        .push(format!("{EGRESS_POLICY_LABEL}={}", plan.policy_digest));
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        out.docker_args.push("-e".into());
        out.docker_args.push(format!("{name}={proxy_url}"));
    }
    out.docker_args.push("-e".into());
    out.docker_args.push("NO_PROXY=".into());
    Ok(out)
}

/// Runs one external command. Injectable so the installer is tested with a
/// recording runner and never touches a real firewall.
pub trait CommandRunner: Send + Sync {
    fn run(&self, program: &str, args: &[String]) -> Result<(), String>;
}

/// Runs the real command; a non-zero exit is an error carrying its stderr.
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<(), String> {
        let out = std::process::Command::new(program)
            .args(args)
            .output()
            .map_err(|e| format!("cannot run {program}: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{program} {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

/// The chain the per-container rules live in.
pub const EGRESS_CHAIN: &str = "FORGE-EGRESS";

/// Built-in chains that must jump to [`EGRESS_CHAIN`]: `INPUT` for traffic
/// to the host (the proxy, DNS), `DOCKER-USER` for traffic docker forwards.
const HOOK_CHAINS: [&str; 2] = ["INPUT", "DOCKER-USER"];

fn program_of(family: Family) -> &'static str {
    match family {
        Family::V4 => "iptables",
        Family::V6 => "ip6tables",
    }
}

fn args_of(line: &str) -> Vec<String> {
    line.split_whitespace().map(String::from).collect()
}

/// Rules installed for one container. Dropping this removes them, so they
/// go away when the step ends on any path.
pub struct InstalledEgress {
    runner: Arc<dyn CommandRunner>,
    /// `(program, args)` of each delete, in reverse install order.
    removals: Vec<(&'static str, Vec<String>)>,
}

impl InstalledEgress {
    /// Remove every installed rule. Safe to call twice.
    pub fn remove(&mut self) {
        for (program, args) in std::mem::take(&mut self.removals) {
            let _ = self.runner.run(program, &args);
        }
    }

    pub fn rule_count(&self) -> usize {
        self.removals.len()
    }
}

impl Drop for InstalledEgress {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Install `rules` into the host firewall for the container whose address
/// in each family is in `sources`. A family with no source address is
/// skipped: a container with no address in that family cannot send in it.
/// If any command fails, what was already installed is removed and the
/// error is returned, so the caller must refuse the step.
pub fn install_egress_rules(
    runner: Arc<dyn CommandRunner>,
    rules: &[Rule],
    sources: &[IpAddr],
) -> Result<InstalledEgress, String> {
    if sources.is_empty() {
        return Err("no container source address to scope egress rules to".into());
    }
    let mut installed = InstalledEgress {
        runner: Arc::clone(&runner),
        removals: Vec::new(),
    };
    for family in [Family::V4, Family::V6] {
        let Some(source) = sources.iter().find(|s| family_of(s) == family) else {
            continue;
        };
        let program = program_of(family);
        // The chain may already exist; any real failure shows in the next
        // commands.
        let _ = runner.run(program, &args_of(&format!("-N {EGRESS_CHAIN}")));
        for hook in HOOK_CHAINS {
            let jump = format!("{hook} -j {EGRESS_CHAIN}");
            if runner
                .run(program, &args_of(&format!("-C {jump}")))
                .is_err()
            {
                let insert = format!("-I {hook} 1 -j {EGRESS_CHAIN}");
                runner
                    .run(program, &args_of(&insert))
                    .map_err(|e| format!("cannot hook {EGRESS_CHAIN} into {hook}: {e}"))?;
            }
        }
        for line in render_iptables(rules, family, EGRESS_CHAIN, *source) {
            runner
                .run(program, &args_of(&line))
                .map_err(|e| format!("cannot install egress rule `{line}`: {e}"))?;
            let delete = line.replacen("-A ", "-D ", 1);
            installed.removals.insert(0, (program, args_of(&delete)));
        }
    }
    Ok(installed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> EgressPlan {
        EgressPlan {
            policy_digest: "sha256:abc".into(),
            proxy: "172.30.0.1:41000".parse().unwrap(),
            dns: "172.30.0.2".parse().unwrap(),
        }
    }

    fn cfg(net: &str) -> SandboxConfig {
        SandboxConfig {
            image: "img".into(),
            network: net.into(),
            ..SandboxConfig::default()
        }
    }

    #[test]
    fn only_the_proxy_and_dns_are_reachable() {
        let rules = egress_rules(&plan()).unwrap();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(
            evaluate(&rules, ip("172.30.0.1"), 41000, Proto::Tcp),
            Verdict::Accept
        );
        assert_eq!(
            evaluate(&rules, ip("172.30.0.2"), 53, Proto::Udp),
            Verdict::Accept
        );
        assert_eq!(
            evaluate(&rules, ip("172.30.0.2"), 53, Proto::Tcp),
            Verdict::Accept
        );
        // Another port on the proxy host, a direct IPv4, metadata, IPv6.
        assert_eq!(
            evaluate(&rules, ip("172.30.0.1"), 22, Proto::Tcp),
            Verdict::Drop
        );
        assert_eq!(
            evaluate(&rules, ip("172.30.0.1"), 41000, Proto::Udp),
            Verdict::Drop
        );
        assert_eq!(
            evaluate(&rules, ip("93.184.216.34"), 443, Proto::Tcp),
            Verdict::Drop
        );
        assert_eq!(
            evaluate(&rules, ip("169.254.169.254"), 80, Proto::Tcp),
            Verdict::Drop
        );
        assert_eq!(
            evaluate(&rules, ip("2606:4700::1"), 443, Proto::Tcp),
            Verdict::Drop
        );
        assert_eq!(
            evaluate(&rules, ip("::1"), 41000, Proto::Tcp),
            Verdict::Drop
        );
        assert_eq!(
            evaluate(&rules, ip("172.30.0.2"), 5353, Proto::Udp),
            Verdict::Drop
        );
    }

    #[test]
    fn rendered_rules_end_in_a_drop_for_each_family() {
        let rules = egress_rules(&plan()).unwrap();
        let src: IpAddr = "172.30.0.9".parse().unwrap();
        let v4 = render_iptables(&rules, Family::V4, "FORGE-EGRESS", src);
        let v6 = render_iptables(&rules, Family::V6, "FORGE-EGRESS", src);
        assert!(v4[0].contains("-d 172.30.0.1 --dport 41000") && v4[0].ends_with("ACCEPT"));
        assert!(v4.last().unwrap().ends_with("-j DROP"), "{v4:?}");
        assert_eq!(
            v6,
            vec!["-A FORGE-EGRESS -s 172.30.0.9 -j DROP".to_string()]
        );
    }

    #[test]
    fn a_v6_proxy_is_accepted_only_in_the_v6_chain() {
        let mut p = plan();
        p.proxy = "[fd00::1]:41000".parse().unwrap();
        let rules = egress_rules(&p).unwrap();
        assert_eq!(
            evaluate(&rules, "fd00::1".parse().unwrap(), 41000, Proto::Tcp),
            Verdict::Accept
        );
        assert_eq!(
            evaluate(&rules, "172.30.0.1".parse().unwrap(), 41000, Proto::Tcp),
            Verdict::Drop
        );
    }

    #[test]
    fn bad_plans_are_refused() {
        let mut p = plan();
        p.proxy = "0.0.0.0:41000".parse().unwrap();
        assert!(egress_rules(&p).is_err());
        let mut p = plan();
        p.policy_digest.clear();
        assert!(egress_rules(&p).is_err());
    }

    #[test]
    fn applying_a_plan_sets_dns_proxy_and_label_on_a_user_network() {
        let out = apply_egress_plan(&cfg("forge-egress-a"), &plan()).unwrap();
        let joined = out.docker_args.join(" ");
        assert!(joined.contains("--dns=172.30.0.2"), "{joined}");
        assert!(
            joined.contains("forge.egress-policy=sha256:abc"),
            "{joined}"
        );
        assert!(
            joined.contains("HTTPS_PROXY=http://172.30.0.1:41000"),
            "{joined}"
        );
    }

    #[test]
    fn open_or_shared_networks_and_bypass_flags_are_refused() {
        for net in ["none", "host", "bridge", "container:x"] {
            assert!(apply_egress_plan(&cfg(net), &plan()).is_err(), "{net}");
        }
        let mut c = cfg("forge-egress-a");
        c.docker_args = vec!["--dns=8.8.8.8".into()];
        assert!(apply_egress_plan(&c, &plan()).is_err());
        let mut c = cfg("forge-egress-a");
        c.docker_args = vec!["--add-host=x:1.2.3.4".into()];
        assert!(apply_egress_plan(&c, &plan()).is_err());
    }

    #[test]
    fn caller_proxy_env_is_dropped() {
        let mut c = cfg("forge-egress-a");
        c.env = vec!["HTTPS_PROXY".into(), "KEEP".into()];
        let out = apply_egress_plan(&c, &plan()).unwrap();
        assert_eq!(out.env, vec!["KEEP".to_string()]);
    }

    #[derive(Default)]
    struct Recorder {
        calls: std::sync::Mutex<Vec<String>>,
        fail_on: Option<&'static str>,
    }

    impl CommandRunner for Recorder {
        fn run(&self, program: &str, args: &[String]) -> Result<(), String> {
            let line = format!("{program} {}", args.join(" "));
            self.calls.lock().unwrap().push(line.clone());
            // A check (`-C`) reports "no such rule" so the hook is added.
            if line.contains(" -C ") {
                return Err("no such rule".into());
            }
            match self.fail_on {
                Some(needle) if line.contains(needle) => Err("denied".into()),
                _ => Ok(()),
            }
        }
    }

    fn sources() -> Vec<IpAddr> {
        vec!["172.30.0.9".parse().unwrap(), "fd00::9".parse().unwrap()]
    }

    #[test]
    fn install_runs_the_rendered_lines_for_both_families_and_removes_them_on_drop() {
        let rec = Arc::new(Recorder::default());
        let rules = egress_rules(&plan()).unwrap();
        let installed = install_egress_rules(rec.clone(), &rules, &sources()).unwrap();
        let calls = rec.calls.lock().unwrap().clone();
        for family in [Family::V4, Family::V6] {
            let src = sources()
                .into_iter()
                .find(|s| family_of(s) == family)
                .unwrap();
            for line in render_iptables(&rules, family, EGRESS_CHAIN, src) {
                let want = format!("{} {line}", program_of(family));
                assert!(calls.contains(&want), "{want} not in {calls:?}");
            }
        }
        assert!(calls.contains(&"iptables -I INPUT 1 -j FORGE-EGRESS".to_string()));
        assert!(calls.contains(&"ip6tables -I DOCKER-USER 1 -j FORGE-EGRESS".to_string()));
        let before = calls.len();
        assert_eq!(installed.rule_count(), 5);
        drop(installed);
        let calls = rec.calls.lock().unwrap().clone();
        let deletes: Vec<&String> = calls[before..].iter().collect();
        assert_eq!(deletes.len(), 5, "{deletes:?}");
        assert!(deletes.iter().all(|c| c.contains(" -D FORGE-EGRESS ")));
        // The last rule installed (a drop) is removed first.
        assert!(deletes[0].ends_with("-j DROP"), "{deletes:?}");
    }

    #[test]
    fn a_failing_install_is_an_error_and_rolls_back_what_it_added() {
        let rec = Arc::new(Recorder {
            fail_on: Some("-j DROP"),
            ..Default::default()
        });
        let rules = egress_rules(&plan()).unwrap();
        let err = install_egress_rules(rec.clone(), &rules, &sources()).err();
        assert!(err.unwrap().contains("cannot install egress rule"));
        let calls = rec.calls.lock().unwrap().clone();
        assert!(
            calls.iter().any(|c| c.contains(" -D FORGE-EGRESS ")),
            "accepted rules must be rolled back: {calls:?}"
        );
    }

    #[test]
    fn a_family_without_a_source_is_skipped_and_no_source_is_refused() {
        let rec = Arc::new(Recorder::default());
        let rules = egress_rules(&plan()).unwrap();
        let v4_only: Vec<IpAddr> = vec!["172.30.0.9".parse().unwrap()];
        let _g = install_egress_rules(rec.clone(), &rules, &v4_only).unwrap();
        assert!(!rec
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("ip6tables")));
        assert!(install_egress_rules(rec, &rules, &[]).is_err());
    }

    #[test]
    fn a_caller_chosen_container_address_is_refused() {
        let mut c = cfg("forge-egress-a");
        c.docker_args = vec!["--ip=172.30.0.2".into()];
        assert!(apply_egress_plan(&c, &plan()).is_err());
    }
}
