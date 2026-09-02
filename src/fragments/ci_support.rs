use forge_flow::parse::action_shim;

/// Answer a `forgectl node` subcommand without dirtying the plan.
fn run_node_command(
    config: &forge_core::config::Config,
    command: NodeCommands,
    now: u64,
) -> CommandOutcome {
    use forge_core::node;
    let key_path = config.node_key_path.value.clone();
    match command {
        NodeCommands::Init => match node::create(&key_path, &init_comment(config)) {
            Ok((identity, node::Created::Generated)) => {
                println!(
                    "Generated this node's key at {}",
                    identity.key_path.display()
                );
                print_node_identity(config, &identity);
                CommandOutcome::ok()
            }
            Ok((identity, node::Created::AlreadyThere)) => {
                // Exit 0 and not a refusal: a second `node init` asked for a
                // key to exist and one does. An agent that runs it at the top
                // of every session must not read that as a failure.
                println!(
                    "This node already has a key at {} \u{2014} keeping it.",
                    identity.key_path.display()
                );
                print_node_identity(config, &identity);
                CommandOutcome::ok()
            }
            Err(why) => {
                eprintln!("Error: {}", why);
                CommandOutcome::failed()
            }
        },

        NodeCommands::Show => {
            match node::load(&key_path) {
                Ok(Some(identity)) => {
                    print_node_identity(config, &identity);
                    CommandOutcome::ok()
                }
                // Not a refusal either, and this is criterion 4's shape: having no
                // node key is the ordinary state of single-player, so the command
                // that reports it answers rather than complains.
                Ok(None) => {
                    println!("This node has no key at {}.", key_path.display());
                    println!(
                        "Nothing needs one: claims, selection and merges work without it, and an \
                     unnamed caller gets a per-process agent name rather than a shared one."
                    );
                    println!("Run `forgectl node init` to make one, before there is a peer to name it to.");
                    print_caller_line(config);
                    CommandOutcome::ok()
                }
                Err(why) => {
                    eprintln!("Error: {}", why);
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::Pair {
            listen,
            port,
            ttl_mins,
            allow_unattended,
            max_skew_secs,
            authorized_keys,
        } => {
            let Some(identity) = node_identity_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to pair into.");
                return CommandOutcome::refused();
            };
            let bind_ip: std::net::IpAddr = match &listen {
                None => std::net::IpAddr::from([127, 0, 0, 1]),
                Some(addr) => match addr.parse() {
                    Ok(ip) => ip,
                    Err(e) => {
                        println!("--listen {addr:?} is not an IP address: {e}");
                        return CommandOutcome::refused();
                    }
                },
            };
            let env_name = config.cluster_secret_env.value.trim().to_string();
            let unattended_secret: Option<(String, Vec<u8>)> = if allow_unattended {
                if env_name.is_empty() {
                    println!(
                        "--allow-unattended needs `cluster.secret_env` set in the global \
                         config; it names nothing."
                    );
                    return CommandOutcome::refused();
                }
                match std::env::var(&env_name) {
                    Ok(v) if !v.is_empty() => Some((env_name.clone(), v.into_bytes())),
                    _ => {
                        println!(
                            "--allow-unattended needs ${env_name} set in this process's \
                             environment; it is unset."
                        );
                        return CommandOutcome::refused();
                    }
                }
            } else {
                None
            };
            let ak_path = match resolve_authorized_keys_path(authorized_keys) {
                Ok(p) => p,
                Err(e) => {
                    println!("{e}");
                    return CommandOutcome::refused();
                }
            };
            let ttl = std::time::Duration::from_secs(ttl_mins.saturating_mul(60));
            let session =
                match forge_core::pairing::PairSession::bind(&identity.id, bind_ip, port, ttl) {
                    Ok(s) => s,
                    Err(e) => {
                        println!("{e}");
                        return CommandOutcome::refused();
                    }
                };
            let addr = match session.local_addr() {
                Ok(a) => a,
                Err(e) => {
                    println!("{e}");
                    return CommandOutcome::refused();
                }
            };
            println!(
                "Pairing open for {ttl_mins}m on {addr} — on the joining node run:\n  \
                 forgectl node join {addr} --code {}",
                session.code_string()
            );
            if unattended_secret.is_some() {
                println!("  (also accepting unattended joins via ${env_name})");
            }
            let repo_bare = forge_core::plan::paths::bare_dir(&store);
            let signer = node::Signer::for_config(config);
            let self_id = identity.id.clone();
            let door = unattended_secret.as_ref().map(|(name, secret)| {
                forge_core::pairing::UnattendedDoor {
                    env_name: name.as_str(),
                    secret: secret.as_slice(),
                    max_skew_secs,
                }
            });
            let run_outcome = session.run(&identity, door, |admission| {
                let entry = forge_core::roster::RosterEntry {
                    id: admission.node_id.clone(),
                    label: admission.label.clone(),
                    url: admission.url.clone(),
                    pubkey: admission.pubkey_line.clone(),
                };
                forge_core::roster::write_entry(
                    &store,
                    &entry,
                    &signer,
                    &format!("admit {}", admission.node_id),
                )?;
                forge_core::access::reconcile(&store, &ak_path, &repo_bare, &self_id).map(|_| ())
            });
            match run_outcome {
                Ok(summary) => {
                    let close = match summary.close {
                        forge_core::pairing::PairClose::SingleClaim => "code claimed",
                        forge_core::pairing::PairClose::TimedOut => "timed out",
                    };
                    println!(
                        "Pairing session closed ({close}); admitted {} peer(s).",
                        summary.admitted.len()
                    );
                    CommandOutcome::ok()
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::Join {
            addr,
            code,
            unattended,
            label,
            authorized_keys,
        } => {
            let Some(identity) = node_identity_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to join into.");
                return CommandOutcome::refused();
            };
            let ak_path = match resolve_authorized_keys_path(authorized_keys) {
                Ok(p) => p,
                Err(e) => {
                    println!("{e}");
                    return CommandOutcome::refused();
                }
            };
            let joined = if unattended {
                let env_name = config.cluster_secret_env.value.trim();
                if env_name.is_empty() {
                    println!(
                        "--unattended needs `cluster.secret_env` set in the global config; it \
                         names nothing."
                    );
                    return CommandOutcome::refused();
                }
                let secret = match std::env::var(env_name) {
                    Ok(v) if !v.is_empty() => v,
                    _ => {
                        println!(
                            "--unattended needs ${env_name} set in this process's environment; \
                             it is unset."
                        );
                        return CommandOutcome::refused();
                    }
                };
                forge_core::pairing::join_via_unattended(
                    &identity,
                    &label,
                    "",
                    &addr,
                    secret.as_bytes(),
                )
            } else {
                let Some(code_text) = code.as_deref() else {
                    println!("`node join` needs --code (or --unattended).");
                    return CommandOutcome::refused();
                };
                let parsed = match forge_core::pairing::PairingCode::parse(code_text) {
                    Ok(c) => c,
                    Err(e) => {
                        println!("{e}");
                        return CommandOutcome::refused();
                    }
                };
                forge_core::pairing::join_via_code(&identity, &label, "", &addr, &parsed)
            };
            match joined {
                Ok(outcome) => {
                    println!("Paired with {}.", outcome.node_id);
                    let entry = forge_core::roster::RosterEntry {
                        id: outcome.node_id.clone(),
                        label: String::new(),
                        url: addr.clone(),
                        pubkey: outcome.pubkey.clone(),
                    };
                    let signer = node::Signer::for_config(config);
                    if let Err(e) = forge_core::roster::write_entry(
                        &store,
                        &entry,
                        &signer,
                        &format!("learn {}", outcome.node_id),
                    ) {
                        eprintln!("Error recording {}: {e}", outcome.node_id);
                        return CommandOutcome::failed();
                    }
                    let repo_bare = forge_core::plan::paths::bare_dir(&store);
                    if let Err(e) =
                        forge_core::access::reconcile(&store, &ak_path, &repo_bare, &identity.id)
                    {
                        eprintln!("Error reconciling {}: {e}", ak_path.display());
                        return CommandOutcome::failed();
                    }
                    println!("Roster updated; syncing.");
                    CommandOutcome::ok()
                }
                Err(e) => {
                    println!("Join refused: {e}");
                    CommandOutcome::refused()
                }
            }
        }

        NodeCommands::List => {
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to list.");
                return CommandOutcome::refused();
            };
            let entries = forge_core::roster::list(&store);
            if entries.is_empty() {
                println!("The roster is empty.");
            } else {
                println!("Roster ({} peer(s)):", entries.len());
                for e in &entries {
                    let label = if e.label.is_empty() {
                        "(no label)"
                    } else {
                        e.label.as_str()
                    };
                    println!("  {}  {label}  {}", e.id, e.url);
                }
            }
            if config.peers.value.is_empty() {
                println!("No bootstrap seeds configured (`peers:` in .forgectl.yaml).");
            } else {
                println!("Bootstrap seeds:");
                for seed in &config.peers.value {
                    match forge_core::roster::classify_seed(&store, seed) {
                        Ok((id, location)) => println!("  known: {id} = {location}"),
                        Err(why) => println!("  {why}"),
                    }
                }
            }
            CommandOutcome::ok()
        }

        NodeCommands::Remove {
            id,
            authorized_keys,
        } => {
            let Some(self_id) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to remove.");
                return CommandOutcome::refused();
            };
            let signer = node::Signer::for_config(config);
            match forge_core::roster::remove_entry(&store, &id, &signer, &format!("revoke {id}")) {
                Ok(true) => {
                    println!(
                        "Revoked {id} in the roster. This node's authorized_keys will drop it \
                         now; every other node keeps ssh access for {id} until it runs \
                         `forgectl node reconcile-keys` itself — there is no sync daemon yet to \
                         do that for it."
                    );
                    match resolve_authorized_keys_path(authorized_keys) {
                        Ok(ak_path) => {
                            let repo_bare = forge_core::plan::paths::bare_dir(&store);
                            match forge_core::access::reconcile(&store, &ak_path, &repo_bare, &self_id)
                            {
                                Ok(r) => println!(
                                    "This node's authorized_keys reconciled: {} admitted, {} revoked.",
                                    r.admitted, r.revoked
                                ),
                                Err(e) => eprintln!(
                                    "Warning: revoked in the roster, but could not reconcile \
                                     authorized_keys: {e}"
                                ),
                            }
                        }
                        Err(e) => eprintln!(
                            "Warning: revoked in the roster, but could not reconcile \
                             authorized_keys: {e}"
                        ),
                    }
                    CommandOutcome::ok()
                }
                Ok(false) => {
                    println!("{id} is not in the roster; nothing to revoke.");
                    CommandOutcome::ok()
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::ReconcileKeys { authorized_keys } => {
            let Some(self_id) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to reconcile.");
                return CommandOutcome::refused();
            };
            let ak_path = match resolve_authorized_keys_path(authorized_keys) {
                Ok(p) => p,
                Err(e) => {
                    println!("{e}");
                    return CommandOutcome::refused();
                }
            };
            let repo_bare = forge_core::plan::paths::bare_dir(&store);
            match forge_core::access::reconcile(&store, &ak_path, &repo_bare, &self_id) {
                Ok(r) => {
                    println!(
                        "Reconciled {}: {} admitted, {} revoked.",
                        ak_path.display(),
                        r.admitted,
                        r.revoked
                    );
                    CommandOutcome::ok()
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::Claim {
            task,
            peers,
            ack_timeout_secs,
            lease_secs,
        } => {
            let Some(self_node) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let caller = forge_core::node::caller_identity(config);
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to claim in.");
                return CommandOutcome::refused();
            };
            let peers = match parse_peers(&peers) {
                Ok(p) => p,
                Err(why) => {
                    println!("{why}");
                    return CommandOutcome::refused();
                }
            };
            match forge_core::claim_ack::attempt_claim(&forge_core::claim_ack::ClaimRequest {
                self_store: &store,
                self_node: &self_node,
                agent: &caller.id,
                task: &task,
                peers: &peers,
                now,
                ack_timeout_secs,
                lease_secs,
            }) {
                Ok(forge_core::claim_ack::ClaimOutcome::Held {
                    agent,
                    since,
                    acked_by,
                    unreachable,
                }) => {
                    println!("Held {task} for {agent} (since {since})");
                    if !acked_by.is_empty() {
                        println!("  acked by: {}", acked_by.join(", "));
                    }
                    if !unreachable.is_empty() {
                        println!(
                            "  unreachable, skipped (suspect): {}",
                            unreachable.join(", ")
                        );
                    }
                    CommandOutcome::ok()
                }
                Ok(forge_core::claim_ack::ClaimOutcome::Nacked { winner }) => {
                    println!("Nacked {task}: {winner} holds it. Not started.");
                    CommandOutcome::refused()
                }
                Err(why) => {
                    eprintln!("Error: {}", why);
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::ReleaseAgentClaims { agent } => {
            let Some(self_node) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to release.");
                return CommandOutcome::refused();
            };
            let released =
                forge_core::claim_ack::release_claims_of_dead_agent(&store, &self_node, &agent);
            if released.is_empty() {
                println!("{agent} held no claims in this node's namespace.");
            } else {
                println!("Released {}: {}", agent, released.join(", "));
            }
            CommandOutcome::ok()
        }

        NodeCommands::WhoHolds {
            task,
            peers,
            lease_secs,
        } => {
            let Some(self_node) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to fold.");
                return CommandOutcome::refused();
            };
            let peers = match parse_peers(&peers) {
                Ok(p) => p,
                Err(why) => {
                    println!("{why}");
                    return CommandOutcome::refused();
                }
            };
            let known: std::collections::HashMap<&str, &std::path::Path> = peers
                .iter()
                .map(|p| (p.node_id.as_str(), p.store.as_path()))
                .collect();
            let reachable = |node: &str| -> bool {
                if node == self_node {
                    return true;
                }
                known
                    .get(node)
                    .is_some_and(|s| forge_core::plan::git::repo_reachable(s))
            };
            let candidates = forge_core::claim_ack::candidates_for(&store, &task);
            match forge_core::claim_ack::winner(&task, &candidates, now, lease_secs, &reachable) {
                Some(c) => println!(
                    "{task}: held by {} (agent {}, since {})",
                    c.node, c.record.agent, c.record.since
                ),
                None => println!("{task}: unclaimed (or every claimant has expired)"),
            }
            CommandOutcome::ok()
        }

        NodeCommands::SyncPlan { peer } => {
            let Some(self_node) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation; nothing to sync into.");
                return CommandOutcome::refused();
            };
            let peer = match parse_peers(std::slice::from_ref(&peer)) {
                Ok(p) => p.into_iter().next().expect("parse_peers of one entry"),
                Err(why) => {
                    println!("{why}");
                    return CommandOutcome::refused();
                }
            };
            if !forge_core::plan::git::repo_reachable(&peer.store) {
                println!(
                    "{} is unreachable at {}; nothing to sync.",
                    peer.node_id,
                    peer.store.display()
                );
                return CommandOutcome::refused();
            }
            let mine = config.forge_protocol_version.value;
            match forge_core::protocol::read_announced(&peer.store, &peer.node_id) {
                None => {
                    println!(
                        "{} has not announced a protocol version (run `forgectl peer-status` \
                         there first); refusing to sync rather than guess whether it is \
                         compatible.",
                        peer.node_id
                    );
                    CommandOutcome::refused()
                }
                Some(theirs) if !forge_core::protocol::compatible(theirs) => {
                    println!(
                        "{}",
                        forge_core::protocol::incompatibility_message(&peer.node_id, mine, theirs)
                    );
                    CommandOutcome::refused()
                }
                Some(theirs) => {
                    let url = match forge_core::plan::git::arg(&peer.store) {
                        Ok(p) => format!("file://{p}"),
                        Err(why) => {
                            eprintln!("Error: {why}");
                            return CommandOutcome::failed();
                        }
                    };
                    match forge_core::plan::sync_plan_from(
                        &store,
                        &url,
                        forge_core::plan::PLAN_BRANCH,
                    ) {
                        Ok(()) => {
                            println!(
                                "{self_node}: synced plan branch from {} (protocol {theirs}, \
                                 compatible with this node's {mine}).",
                                peer.node_id
                            );
                            CommandOutcome::ok()
                        }
                        Err(why) => {
                            eprintln!("Error: {why}");
                            CommandOutcome::failed()
                        }
                    }
                }
            }
        }
    }
}

/// This node's own protocol-version report: announce this node's resolved
/// `forge_protocol_version` into its own plan store, and print it alongside
/// the compatible range this build accepts from a peer. See
/// `Commands::PeerStatus`'s doc comment and `forge_core::protocol`'s module
/// docs for why this is a ref write rather than a network service.
///
/// Also announces this node's `node.labels` (`scheduled-mode-dag`'s
/// `runs-on:` match) in the same call — one report, two facts, the same ref
/// namespace `announce`/`announce_labels` both write into — rather than a
/// second command or a second channel for what is still "what this node
/// is/can do".
fn run_peer_status(config: &forge_core::config::Config, now: u64) -> CommandOutcome {
    let key_path = config.node_key_path.value.clone();
    let Some(self_node) = node_id_or_refuse(&key_path) else {
        return CommandOutcome::refused();
    };
    let Some(store) = config.store_path.clone() else {
        println!("No plan store resolved for this invocation; nothing to announce into.");
        return CommandOutcome::refused();
    };
    let version = config.forge_protocol_version.value;
    if let Err(why) = forge_core::protocol::announce(&store, &self_node, version) {
        eprintln!("Error: {why}");
        return CommandOutcome::failed();
    }
    let labels = config.node_labels.value.clone();
    if let Err(why) = forge_core::protocol::announce_labels(&store, &self_node, &labels) {
        eprintln!("Error: {why}");
        return CommandOutcome::failed();
    }
    // Measured capacity — same computation and same slot files `ci capacity` uses.
    let capacity = forge_ci::capacity::current_capacity_announce(config, now);
    if let Err(why) = forge_core::protocol::announce_capacity(&store, &self_node, &capacity) {
        eprintln!("Error: {why}");
        return CommandOutcome::failed();
    }
    println!("Node id: {self_node}");
    println!(
        "Protocol version: {version} (this build accepts {}-{})",
        forge_core::protocol::MIN_COMPATIBLE_PROTOCOL_VERSION,
        forge_core::protocol::PROTOCOL_VERSION
    );
    if labels.is_empty() {
        println!("Labels: (none) \u{2014} set node.labels in the global config so a runs-on: step can be matched to this node");
    } else {
        println!("Labels: {}", labels.join(", "));
    }
    println!(
        "Capacity: slots {}/{} {} (load {:.2}) raw {}m/{}B/{}B usable {}m/{}B/{}B reserved {}m/{}B/{}B free {}m/{}B/{}B",
        capacity.slots_free,
        capacity.slots_total,
        capacity.slots_which,
        capacity.load,
        capacity.raw.cpu_millicores,
        capacity.raw.memory_bytes,
        capacity.raw.disk_bytes,
        capacity.usable.cpu_millicores,
        capacity.usable.memory_bytes,
        capacity.usable.disk_bytes,
        capacity.reserved.cpu_millicores,
        capacity.reserved.memory_bytes,
        capacity.reserved.disk_bytes,
        capacity.free.cpu_millicores,
        capacity.free.memory_bytes,
        capacity.free.disk_bytes,
    );
    CommandOutcome::ok()
}

fn run_peers(
    config: &forge_core::config::Config,
    json: bool,
    raw_peers: &[String],
    now: u64,
) -> CommandOutcome {
    let Some(store) = config.store_path.clone() else {
        println!("No plan store resolved for this invocation; nothing to list.");
        return CommandOutcome::refused();
    };
    let self_node = match forge_core::node::load(&config.node_key_path.value) {
        Ok(Some(id)) => Some(id.id),
        _ => None,
    };
    // Parse --peer flags for liveness checks (same as ci-worker and node claim).
    let peers = match parse_peers(raw_peers) {
        Ok(p) => p,
        Err(why) => {
            println!("{why}");
            return CommandOutcome::refused();
        }
    };
    let peer_map: std::collections::HashMap<String, std::path::PathBuf> = peers
        .into_iter()
        .map(|p| (p.node_id, p.store))
        .collect();
    // Collect node ids: self plus roster entries plus any announced capacity plus explicit --peer ids.
    let mut node_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if let Some(id) = self_node.clone() {
        node_ids.insert(id);
    }
    for entry in forge_core::roster::list(&store) {
        node_ids.insert(entry.id);
    }
    for id in peer_map.keys() {
        node_ids.insert(id.clone());
    }
    // Also include any node that has a capacity announcement even if not in roster/self (harness case).
    let output = forge_core::plan::git::run(&store, &["for-each-ref", "--format=%(refname)", "refs/forge/"]);
    if output.ok {
        for line in output.stdout.lines() {
            if let Some(rest) = line.strip_prefix("refs/forge/") {
                if let Some((node, _)) = rest.split_once('/') {
                    node_ids.insert(node.to_string());
                }
            }
        }
    }
    let mut entries = Vec::new();
    for node_id in &node_ids {
        let is_reachable = if Some(node_id.as_str()) == self_node.as_deref() {
            true
        } else if let Some(path) = peer_map.get(node_id) {
            forge_core::plan::git::repo_reachable(path)
        } else {
            true
        };
        let capacity = if Some(node_id.as_str()) == self_node.as_deref() {
            let cap = forge_core::protocol::effective_capacity(&store, node_id, true);
            if cap.is_zero() {
                forge_ci::capacity::current_capacity_announce(config, 0)
            } else {
                cap
            }
        } else if let Some(peer_store) = peer_map.get(node_id) {
            if is_reachable {
                forge_core::protocol::effective_capacity_at(peer_store, node_id, true, now)
            } else {
                forge_core::protocol::CapacityAnnounce::zero()
            }
        } else {
            forge_core::protocol::effective_capacity_at(&store, node_id, is_reachable, now)
        };
        let labels = if let Some(peer_store) = peer_map.get(node_id) {
            if is_reachable {
                forge_core::protocol::read_announced_labels(peer_store, node_id)
            } else {
                Vec::new()
            }
        } else {
            forge_core::protocol::read_announced_labels(&store, node_id)
        };
        // A readable ref is not enough: an old announcement is zero capacity
        // by the same liveness policy the worker uses for a stopped peer.
        let reachable_flag = if Some(node_id.as_str()) == self_node.as_deref() {
            true
        } else if peer_map.contains_key(node_id) {
            is_reachable && !capacity.is_zero()
        } else {
            !capacity.is_zero()
        };
        entries.push(serde_json::json!({
            "node": node_id,
            "labels": labels,
            "capacity": capacity,
            "reachable": reachable_flag,
        }));
    }
    if json {
        return print_json(&serde_json::json!({ "peers": entries }));
    }
    if entries.is_empty() {
        println!("No peers known.");
        return CommandOutcome::ok();
    }
    for entry in &entries {
        let node = entry["node"].as_str().unwrap_or("?");
        let reachable = entry["reachable"].as_bool().unwrap_or(false);
        let cap: forge_core::protocol::CapacityAnnounce = serde_json::from_value(entry["capacity"].clone()).unwrap_or_else(|_| forge_core::protocol::CapacityAnnounce::zero());
        let labels = entry["labels"].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        if !reachable {
            println!("{} unreachable (capacity 0) labels: {}", node, if labels.is_empty() { "(none)".to_string() } else { labels });
            continue;
        }
        println!(
            "{} reachable slots {}/{} {} load {:.2} free {}m/{}B/{}B reserved {}m/{}B/{}B labels: {}",
            node,
            cap.slots_free,
            cap.slots_total,
            cap.slots_which,
            cap.load,
            cap.free.cpu_millicores,
            cap.free.memory_bytes,
            cap.free.disk_bytes,
            cap.reserved.cpu_millicores,
            cap.reserved.memory_bytes,
            cap.reserved.disk_bytes,
            if labels.is_empty() { "(none)".to_string() } else { labels }
        );
        if cap.running.is_empty() {
            println!("  running: (none)");
        } else {
            println!("  running: {}", cap.running.join("; "));
        }
        // Per-resource explainability: if a pessimistic job wouldn't fit, say which resource is short.
        let pessimistic = forge_ci::capacity::Pessimistic::default();
        let est = forge_ci::capacity::JobEstimate::pessimistic(&pessimistic);
        let estimate = forge_core::protocol::ResourceAmounts {
            cpu_millicores: est.cpu_millicores,
            memory_bytes: est.memory_bytes,
            disk_bytes: est.disk_bytes,
        };
        if let Some(reason) = forge_core::protocol::capacity_short_reason(&cap, &estimate) {
            println!("  would not fit pessimistic job: {}", reason);
        }
    }
    CommandOutcome::ok()
}

/// Parse repeated `--peer-repo <node-id>=<path>` flags into
/// [`forge_core::ci_queue::RepoPeer`]s — the code-repo twin of
/// [`parse_peers`], kept a separate function (rather than the same one) for
/// the reason `forge_core::ci_queue::RepoPeer`'s own doc comment gives: a
/// code-repo address and a plan-store address are not the same peer, even
/// when they name the same node.
pub fn parse_repo_peers(raw: &[String]) -> Result<Vec<forge_core::ci_queue::RepoPeer>, String> {
    raw.iter()
        .map(|spec| {
            let (node_id, path) = spec.split_once('=').ok_or_else(|| {
                format!("--peer-repo {spec:?} is not `<node-id>=<path>` (missing `=`)")
            })?;
            if node_id.is_empty() || path.is_empty() {
                return Err(format!(
                    "--peer-repo {spec:?} is not `<node-id>=<path>` (empty node id or path)"
                ));
            }
            Ok(forge_core::ci_queue::RepoPeer {
                node_id: node_id.to_string(),
                repo: std::path::PathBuf::from(path),
            })
        })
        .collect()
}

/// Everything `forgectl ci-enqueue` needs off the command line.
pub struct CiEnqueueArgs {
    sha: String,
    step: String,
    workflow: String,
    image: Option<String>,
    repo: Option<PathBuf>,
    peer_repos: Vec<String>,
    json: bool,
}

/// `forgectl ci-enqueue`: publish one step so any node's `ci-worker` can pull
/// it. See `Commands::CiEnqueue`'s doc comment for the ordering guarantee
/// this refuses to violate.
fn run_ci_enqueue(
    config: &forge_core::config::Config,
    args: &CiEnqueueArgs,
    now: u64,
) -> CommandOutcome {
    let key_path = config.node_key_path.value.clone();
    let Some(self_node) = node_id_or_refuse(&key_path) else {
        return CommandOutcome::refused();
    };
    let Some(store) = config.store_path.clone() else {
        println!("No plan store resolved for this invocation; nothing to queue into.");
        return CommandOutcome::refused();
    };
    let Some(image) = args.image.as_deref().filter(|i| !i.is_empty()) else {
        eprintln!(
            "ci-enqueue has no image to confine the step in \u{2014} pass --image (see \
             docs/technical/universal-isolation.md: there is no unconfined fallback)"
        );
        return CommandOutcome::refused();
    };
    let definition = match read_step_definition(&args.step) {
        Ok(text) => text,
        Err(why) => {
            eprintln!("{}", why);
            return CommandOutcome::refused();
        }
    };
    let parsed = match forge_ci::exec::parse_step_yaml(&definition) {
        Ok(parsed) => parsed,
        Err(why) => {
            eprintln!("{}", why);
            return CommandOutcome::refused();
        }
    };
    let code_peers = match parse_repo_peers(&args.peer_repos) {
        Ok(p) => p,
        Err(why) => {
            println!("{why}");
            return CommandOutcome::refused();
        }
    };
    let repo = args
        .repo
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    match forge_core::ci_queue::enqueue(&forge_core::ci_queue::EnqueueRequest {
        repo: &repo,
        plan_store: &store,
        self_node: &self_node,
        sha: &args.sha,
        workflow: &args.workflow,
        step: &parsed.step,
        image: Some(image),
        code_peers: &code_peers,
        now,
    }) {
        Ok(record) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "job_id": record.job_id,
                        "sha": record.sha,
                        "workflow": record.workflow,
                        "step": record.step.id,
                        "image": record.image,
                        "job_ref": record.job_ref,
                        "source_node": record.source_node,
                        "enqueued_at": record.enqueued_at,
                    })
                );
            } else {
                println!(
                    "Queued {} ({} {} on {}); reachable at {} peer repo(s).",
                    record.job_id,
                    record.workflow,
                    record.step.id,
                    &record.sha[..record.sha.len().min(12)],
                    code_peers.len(),
                );
            }
            CommandOutcome::ok()
        }
        Err(why) => {
            eprintln!("Error: {}", why);
            CommandOutcome::refused()
        }
    }
}

/// Everything `forgectl ci-worker` needs off the command line.
pub struct CiWorkerArgs {
    peers: Vec<String>,
    slots: usize,
    repo: Option<PathBuf>,
    ack_timeout_secs: u64,
    lease_secs: u64,
    log_root: Option<PathBuf>,
    work_root: Option<PathBuf>,
    slot_dir: Option<PathBuf>,
    json: bool,
}

/// `forgectl ci-worker`: one pull-scheduling pass. See `Commands::CiWorker`'s
/// doc comment and `forge_ci::worker`'s module docs for what this composes.
fn run_ci_worker(
    config: &forge_core::config::Config,
    args: &CiWorkerArgs,
    now: u64,
) -> CommandOutcome {
    let key_path = config.node_key_path.value.clone();
    let Some(self_node) = node_id_or_refuse(&key_path) else {
        return CommandOutcome::refused();
    };
    let Some(store) = config.store_path.clone() else {
        println!("No plan store resolved for this invocation; nothing to claim in.");
        return CommandOutcome::refused();
    };
    if args.slots == 0 {
        eprintln!("--slots 0 means this node runs nothing; pass at least 1.");
        return CommandOutcome::refused();
    }
    let peers = match parse_peers(&args.peers) {
        Ok(p) => p,
        Err(why) => {
            println!("{why}");
            return CommandOutcome::refused();
        }
    };
    let caller = forge_core::node::caller_identity(config);
    let labels = config.node_labels.value.clone();
    let repo = args
        .repo
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let node_root = forge_ci::log::node_root(config);
    let log_root = args
        .log_root
        .clone()
        .unwrap_or_else(|| forge_ci::log::log_root(config));
    let work_root = args
        .work_root
        .clone()
        .unwrap_or_else(|| node_root.join("ci-exec"));
    let slot_dir = args
        .slot_dir
        .clone()
        .unwrap_or_else(|| node_root.join("slots"));

    let headroom = forge_ci::capacity::headroom_from_config(config);
    let pessimistic = forge_ci::capacity::pessimistic_from_config(config);
    let request = forge_ci::worker::WorkerRequest {
        plan_store: &store,
        self_node: &self_node,
        agent: &caller.id,
        repo: &repo,
        peers: &peers,
        labels: &labels,
        slots: args.slots,
        slot_dir: &slot_dir,
        work_root: &work_root,
        log_root: &log_root,
        now,
        ack_timeout_secs: args.ack_timeout_secs,
        lease_secs: args.lease_secs,
        state_dir: &config.state_dir.value,
        headroom,
        pessimistic,
    };

    match forge_ci::worker::run_once(&request) {
        Ok(forge_ci::worker::WorkerOutcome::Busy { total }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "busy": true, "slots": total, "ran": false })
                );
            } else {
                println!(
                    "ci-worker: busy {}/{} \u{2014} nothing was run",
                    total, total
                );
            }
            // 6, not 1 — matches `ci-exec`'s own "checked, said no, did
            // nothing" reading: a dispatcher (or the operator's own retry
            // loop) reads this as "ask again shortly", not as an incident.
            CommandOutcome::refused()
        }
        Ok(forge_ci::worker::WorkerOutcome::Idle { considered }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "ran": false, "idle": true, "considered": considered })
                );
            } else {
                println!(
                    "ci-worker: nothing to run ({considered} candidate(s) considered, none \
                     claimable)."
                );
            }
            CommandOutcome::ok()
        }
        Ok(forge_ci::worker::WorkerOutcome::NoCapacity { considered, reasons }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "ran": false, "capacity": false, "considered": considered, "reasons": reasons })
                );
            } else {
                println!("ci-worker: {considered} candidate(s) fit this node's labels but none fit its current capacity:");
                for reason in reasons {
                    println!("  {reason}");
                }
            }
            CommandOutcome::ok()
        }
        Ok(forge_ci::worker::WorkerOutcome::ClaimedButCouldNotRun { job_id, reason }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "ran": false, "job_id": job_id, "note": reason })
                );
            } else {
                println!("ci-worker: claimed {job_id} but could not run it: {reason}");
            }
            CommandOutcome::refused()
        }
        Ok(forge_ci::worker::WorkerOutcome::Ran {
            job_id,
            sha,
            step_id,
            report,
        }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ran": true,
                        "job_id": job_id,
                        "conclusion": report.conclusion_label(),
                        "sha": sha,
                        "step": step_id,
                        "exit_code": report.exit_code,
                        "slot": report.slot,
                        "duration_secs": report.duration_secs,
                        "log": report.log.as_ref().map(|p| p.display().to_string()),
                        "log_note": report.log_note,
                        "outcome": report.outcome,
                    })
                );
            } else {
                println!(
                    "ci-worker: ran {job_id} ({step_id} at {}) \u{2014} conclusion={} \
                     duration={}s",
                    &sha[..sha.len().min(12)],
                    report.conclusion_label(),
                    report.duration_secs,
                );
            }
            CommandOutcome::ok()
        }
        Err(why) => {
            eprintln!("Error: {}", why);
            CommandOutcome::failed()
        }
    }
}

/// This node's id, or `None` after printing why the peer-ack commands cannot
/// run without one. Every `refs/forge/<node-id>/...` write needs a namespace
/// to write into (§2), so a caller with no key cannot participate — unlike
/// `claim`/`select-next`, which fall back to a bare agent name, there is no
/// meaningful fallback for a *namespace*.
pub fn node_id_or_refuse(key_path: &std::path::Path) -> Option<String> {
    match forge_core::node::load(key_path) {
        Ok(Some(identity)) => Some(identity.id),
        Ok(None) => {
            println!(
                "This node has no key at {}. The peer-ack claim protocol needs a node id to \
                 name its own ref namespace — run `forgectl node init` first.",
                key_path.display()
            );
            None
        }
        Err(why) => {
            println!(
                "Could not read this node's key at {}: {why}",
                key_path.display()
            );
            None
        }
    }
}

/// This node's full identity, or `None` after printing why `pair`/`join`
/// cannot run without one — both need a key of their own to admit or be
/// admitted with, not just an id to write a namespace under.
fn node_identity_or_refuse(key_path: &std::path::Path) -> Option<forge_core::node::NodeIdentity> {
    match forge_core::node::load(key_path) {
        Ok(Some(identity)) => Some(identity),
        Ok(None) => {
            println!(
                "This node has no key at {}. Run `forgectl node init` first — pairing needs a \
                 key of this node's own.",
                key_path.display()
            );
            None
        }
        Err(why) => {
            println!(
                "Could not read this node's key at {}: {why}",
                key_path.display()
            );
            None
        }
    }
}

/// Where this node's own `authorized_keys` lives: always `--authorized-keys`,
/// with **no default**.
///
/// Deliberately not `~/.ssh/authorized_keys` when the flag is absent: a
/// default there means one missing `--authorized-keys` silently rewrites the
/// real file sshd reads on this host, for every human and every other tool
/// with a line in it, and the failure mode is not a loud error — it is a
/// managed block quietly appended to somebody's actual credentials file.
/// Forcing the flag every time is the whole of "the operator says where this
/// goes", the same reason a bootstrap seed cannot be treated as the roster.
fn resolve_authorized_keys_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    explicit.ok_or_else(|| {
        "--authorized-keys is required: this writes a forced-command block into a real \
         authorized_keys file, so nothing here guesses which one."
            .to_string()
    })
}

/// Parse repeated `--peer <node-id>=<path>` flags into [`forge_core::claim_ack::Peer`]s.
fn parse_peers(raw: &[String]) -> Result<Vec<forge_core::claim_ack::Peer>, String> {
    raw.iter()
        .map(|spec| {
            let (node_id, path) = spec.split_once('=').ok_or_else(|| {
                format!("--peer {spec:?} is not `<node-id>=<path>` (missing `=`)")
            })?;
            if node_id.is_empty() || path.is_empty() {
                return Err(format!(
                    "--peer {spec:?} is not `<node-id>=<path>` (empty node id or path)"
                ));
            }
            Ok(forge_core::claim_ack::Peer {
                node_id: node_id.to_string(),
                store: std::path::PathBuf::from(path),
            })
        })
        .collect()
}

/// The comment ssh-keygen stamps into the key, so an operator reading
/// `authorized_keys` on a peer can tell which node a line is.
///
/// The node label when the operator set one, and the hostname otherwise. Both
/// are labels, not identity: the id is the fingerprint, and this string is
/// never read back by anything.
fn init_comment(config: &forge_core::config::Config) -> String {
    let label = config.node_label.value.trim();
    if !label.is_empty() {
        return format!("forgectl node {}", label);
    }
    match std::env::var("HOSTNAME") {
        Ok(host) if !host.trim().is_empty() => format!("forgectl node {}", host.trim()),
        _ => "forgectl node".to_string(),
    }
}

/// Print this node's identity, and say what each line is for.
fn print_node_identity(
    config: &forge_core::config::Config,
    identity: &forge_core::node::NodeIdentity,
) {
    println!("Node id:      {}", identity.id);
    println!("Fingerprint:  {}", identity.openssh_fingerprint);
    let label = config.node_label.value.trim();
    if label.is_empty() {
        println!("Label:        (none) \u{2014} set node.label in the global config; it is an alias, never the id");
    } else {
        println!(
            "Label:        {} (an alias, from {}; the id above is the identity)",
            label,
            config.node_label.layer.describe(config)
        );
    }
    println!("Private key:  {}", identity.key_path.display());
    println!("Public key:   {}", identity.public_key);
    println!("  That line is what goes in a peer's authorized_keys.");
    println!(
        "  Peer traffic presents it as: {}",
        forge_core::node::ssh_command(&identity.key_path)
    );
    println!("  Plan and CI commits from this node are signed with it.");
    println!("  {}", forge_core::node::SIGNING_IS_ATTRIBUTION);
    print_caller_line(config);
}

/// The agent id this process would claim under, and where its two halves came
/// from.
fn print_caller_line(config: &forge_core::config::Config) {
    let caller = forge_core::node::caller_identity(config);
    println!("Agent id:     {}", caller.id);
    println!("  name half:  {} \u{2014} {}", caller.name, caller.origin());
}

/// Everything `forgectl ci-exec` needs, off the command line and the node's own
/// config — and nothing off the plan.
///
/// A struct rather than nine arguments because the whole point of the command
/// is the shape of its input: `(sha, step, image)` plus the directories this
/// node keeps scratch in. `forge_ci::exec::CiExec` takes every path
/// explicitly, so the defaults filled in here are what a *local* caller gets
/// and not something the executor discovers for itself.
pub struct CiExecArgs {
    pub sha: String,
    pub step: String,
    pub image: Option<String>,
    pub repo: Option<PathBuf>,
    pub slots: usize,
    pub log_root: Option<PathBuf>,
    pub work_root: Option<PathBuf>,
    pub slot_dir: Option<PathBuf>,
    pub json: bool,
}

/// Read a step definition from a file, or from stdin when `path` is `-`.
pub fn read_step_definition(path: &str) -> Result<String, String> {
    if path == "-" {
        use std::io::Read;
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| format!("cannot read the step definition from stdin: {}", e))?;
        return Ok(text);
    }
    std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {}", path, e))
}

/// Run one step at one sha, holding no plan state.
///
/// `db_flag` is whether the caller typed `--db`. It is refused rather than
/// ignored: this command has no plan access by design, so a caller who named a
/// plan store believes something about it that is not true, and silently doing
/// the right thing would leave them believing it.
fn run_ci_exec(
    config: &forge_core::config::Config,
    args: &CiExecArgs,
    db_flag: bool,
    now: u64,
) -> CommandOutcome {
    if db_flag {
        eprintln!(
            "ci-exec takes no --db: it is given a sha, a step and an image, and reads no plan. \
             Drop the flag; if you meant to record the result against a feature, that is \
             `forgectl run-ci <id>`."
        );
        return CommandOutcome::refused();
    }
    if args.slots == 0 {
        eprintln!("--slots 0 means this node runs nothing; pass at least 1.");
        return CommandOutcome::refused();
    }

    let definition = match read_step_definition(&args.step) {
        Ok(text) => text,
        Err(why) => {
            eprintln!("{}", why);
            return CommandOutcome::refused();
        }
    };
    let parsed = match forge_ci::exec::parse_step_yaml(&definition) {
        Ok(parsed) => parsed,
        Err(why) => {
            eprintln!("{}", why);
            return CommandOutcome::refused();
        }
    };

    let node_root = forge_ci::log::node_root(config);
    let repo = args
        .repo
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let log_root = args
        .log_root
        .clone()
        .unwrap_or_else(|| forge_ci::log::log_root(config));
    let work_root = args
        .work_root
        .clone()
        .unwrap_or_else(|| node_root.join("ci-exec"));
    let slot_dir = args
        .slot_dir
        .clone()
        .unwrap_or_else(|| node_root.join("slots"));

    let request = forge_ci::exec::CiExec {
        repo: &repo,
        sha: &args.sha,
        workflow: &parsed.workflow,
        workflow_hash: &parsed.workflow_hash,
        step: &parsed.step,
        image: args.image.as_deref(),
        log_root: &log_root,
        work_root: &work_root,
        slot_dir: &slot_dir,
        slots: args.slots,
        now,
    };

    match forge_ci::exec::ci_exec(&request) {
        Ok(forge_ci::exec::CiExecResult::Busy { total }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "busy": true, "slots": total, "ran": false })
                );
            } else {
                println!("ci-exec: busy {}/{} — nothing was run", total, total);
            }
            // 6 and not 1: the node checked, said no, and did nothing — no
            // worktree, no log, no slot held. A dispatcher reads this as "ask
            // another node", which is a normal branch and not an incident.
            CommandOutcome::refused()
        }
        Ok(forge_ci::exec::CiExecResult::Ran(report)) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ran": true,
                        "conclusion": report.conclusion_label(),
                        "sha": args.sha,
                        "step": parsed.step.id,
                        "image": args.image,
                        "exit_code": report.exit_code,
                        "slot": report.slot,
                        "duration_secs": report.duration_secs,
                        "cost": report.cost,
                        "log": report.log.as_ref().map(|p| p.display().to_string()),
                        "log_note": report.log_note,
                        "cleaned_up": report.cleaned_up,
                        "cleanup_note": report.cleanup_note,
                        "outcome": report.outcome,
                    })
                );
            } else {
                println!(
                    "ci-exec: conclusion={} step={} sha={} slot={} exit={} duration={}s{}{}{}",
                    report.conclusion_label(),
                    parsed.step.id,
                    args.sha,
                    report.slot,
                    match report.exit_code {
                        Some(code) => code.to_string(),
                        None => "none".to_string(),
                    },
                    report.duration_secs,
                    match &report.log {
                        Some(path) => format!(" log={}", path.display()),
                        None => String::new(),
                    },
                    match &report.log_note {
                        Some(note) => format!(" ({})", note),
                        None => String::new(),
                    },
                    match &report.cleanup_note {
                        Some(note) => format!(" cleanup: {}", note),
                        None => String::new(),
                    },
                );
            }
            // A step that ran answered the question it was asked, so a red
            // conclusion is still exit 0 with the verdict on stdout — the same
            // reading `run-ci` makes of a failing gate. See the table in
            // `forge_core::exit`.
            CommandOutcome::ok()
        }
        Err(why) => {
            eprintln!("{}", why);
            // The refusals this can carry — a prompt step handed to forgectl,
            // a sha git does not have — are all "checked, and no", and none of
            // them ran anything.
            CommandOutcome::refused()
        }
    }
}

/// The `forgectl ci` group. Never returns a dirty outcome from either arm: neither
/// touches the plan, so there is nothing for the caller to save.
fn run_ci_command(db: &Database, command: CiCommands, now: u64) -> CommandOutcome {
    let root = forge_ci::log::log_root(db.config());
    match command {
        CiCommands::Cost { step, json } => {
            let report = match forge_ci::log::costs(&root, &step) {
                Ok(report) => report,
                Err(why) => {
                    eprintln!("Error: {}", why);
                    return CommandOutcome::failed();
                }
            };
            if json {
                let rendered = print_json(&serde_json::json!({
                    "step": step,
                    "estimates": report.estimates,
                    "unreadable": report.unreadable,
                }));
                if !report.unreadable.is_empty() {
                    return CommandOutcome::failed();
                }
                return rendered;
            }
            if report.estimates.is_empty() && report.unreadable.is_empty() {
                println!("ci cost {}: no data", step);
            } else if report.estimates.is_empty() {
                println!("ci cost {}: no readable data", step);
            } else {
                let show = |name: &str, unit: &str, value: &Option<forge_ci::log::MetricEstimate>| {
                    match value {
                        Some(value) => println!(
                            "  {}: median={}{} p90={}{} samples={}",
                            name, value.median, unit, value.p90, unit, value.samples
                        ),
                        None => println!("  {}: unknown", name),
                    }
                };
                for estimate in &report.estimates {
                    println!(
                        "ci cost {}: workflow={} hash={} image={} runs={}",
                        step,
                        estimate.key.workflow,
                        estimate.key.workflow_hash,
                        estimate.key.image,
                        estimate.runs
                    );
                    show("wall", "ms", &estimate.wall_time_ms);
                    show("cpu", "us", &estimate.cpu_time_usec);
                    show(
                        "cpu demand",
                        "m",
                        &estimate.average_cpu_millicores,
                    );
                    match &estimate.milli_steps_per_cpu_hour {
                        Some(value) => println!(
                            "  cpu efficiency: median={}.{:03} steps/cpu-hour p90={}.{:03} steps/cpu-hour samples={}",
                            value.median / 1000,
                            value.median % 1000,
                            value.p90 / 1000,
                            value.p90 % 1000,
                            value.samples
                        ),
                        None => println!("  cpu efficiency: unknown"),
                    }
                    show("peak memory", "B", &estimate.peak_memory_bytes);
                    show("worktree disk", "B", &estimate.worktree_disk_bytes);
                    show("container disk", "B", &estimate.container_disk_bytes);
                    show("total disk", "B", &estimate.disk_bytes);
                }
            }
            for why in &report.unreadable {
                eprintln!("Error: {}", why);
            }
            if report.unreadable.is_empty() {
                CommandOutcome::ok()
            } else {
                CommandOutcome::failed()
            }
        }

        CiCommands::Grep { pattern, json } => {
            let report = match forge_ci::log::grep(&root, &pattern) {
                Ok(report) => report,
                Err(why) => {
                    eprintln!("Error: {}", why);
                    return CommandOutcome::failed();
                }
            };
            let rendered = if json {
                print_json(&grep_json(&root, &pattern, &report))
            } else {
                for line in grep_lines(&root, &pattern, &report) {
                    println!("{}", line);
                }
                CommandOutcome::ok()
            };
            // A search that could not open a partition is not an empty search,
            // and a script has no other way to tell the two apart.
            if !report.unreadable.is_empty() {
                return CommandOutcome::failed();
            }
            rendered
        }

        CiCommands::Prune { dry_run } => {
            match forge_ci::log::prune(&root, db, now, dry_run) {
                Ok(report) => {
                    for line in report.lines() {
                        println!("{}", line);
                    }
                    CommandOutcome::ok()
                }
                // The report travels with the failure: this command deletes
                // directories oldest first, so what it managed before it
                // stopped is the half that cannot be undone and has to be
                // printed.
                Err(failure) => {
                    for line in failure.lines() {
                        println!("{}", line);
                    }
                    CommandOutcome::failed()
                }
            }
        }

        CiCommands::Capacity { json } => {
            let cfg = db.config();
            let node_root = forge_ci::log::node_root(cfg);
            let slot_dir = node_root.join("slots");
            let disk_dir = node_root.join("capacity").join("disk");
            let raw = forge_ci::capacity::observe_raw(&cfg.state_dir.value, &node_root);
            let usable = forge_ci::capacity::usable_from_raw(&raw, &forge_ci::capacity::headroom_from_config(cfg));
            let reserved = forge_ci::capacity::current_reserved(&slot_dir, &disk_dir);
            let (total_slots, which) = forge_ci::capacity::effective_slots(cfg, &raw);
            let free = forge_ci::capacity::Reserved {
                cpu_millicores: usable.cores_millicores.saturating_sub(reserved.cpu_millicores),
                memory_bytes: usable.memory_bytes.saturating_sub(reserved.memory_bytes),
                disk_bytes: usable.disk_bytes.saturating_sub(reserved.disk_bytes),
            };
            if json {
                return print_json(&serde_json::json!({
                    "raw": { "cores_millicores": raw.cores_millicores, "memory_bytes": raw.memory_bytes, "disk_bytes": raw.disk_bytes },
                    "usable": { "cores_millicores": usable.cores_millicores, "memory_bytes": usable.memory_bytes, "disk_bytes": usable.disk_bytes },
                    "reserved": { "cpu_millicores": reserved.cpu_millicores, "memory_bytes": reserved.memory_bytes, "disk_bytes": reserved.disk_bytes },
                    "free": { "cpu_millicores": free.cpu_millicores, "memory_bytes": free.memory_bytes, "disk_bytes": free.disk_bytes },
                    "slots_total": total_slots,
                    "slots_which": which,
                    "headroom": { "cpu": cfg.ci_cpu_headroom.value, "memory": cfg.ci_memory_headroom.value, "disk": cfg.ci_disk_headroom.value },
                }));
            }
            println!("capacity computed: cores={}m memory={}B disk={}B", raw.cores_millicores, raw.memory_bytes, raw.disk_bytes);
            println!("capacity usable (after headroom cpu={:.2} mem={:.2} disk={:.2}): cores={}m memory={}B disk={}B", cfg.ci_cpu_headroom.value, cfg.ci_memory_headroom.value, cfg.ci_disk_headroom.value, usable.cores_millicores, usable.memory_bytes, usable.disk_bytes);
            println!("capacity reserved: cpu={}m memory={}B disk={}B", reserved.cpu_millicores, reserved.memory_bytes, reserved.disk_bytes);
            println!("capacity free: cpu={}m memory={}B disk={}B", free.cpu_millicores, free.memory_bytes, free.disk_bytes);
            let limit_which = if cfg.ci_max_concurrent.value.is_some() { "override (ci.max_concurrent)" } else { "derived" };
            println!("limit: {} slots ({})", total_slots, limit_which);
            CommandOutcome::ok()
        }

        CiCommands::Lint { file, json } => {
            let result = lint_workflow_file(&file);
            if json {
                return print_json(&serde_json::json!({
                    "file": file.display().to_string(),
                    "supported": result.supported,
                    "unsupported": result.unsupported,
                    "errors": result.errors,
                }));
            }
            if result.supported.is_empty() && result.unsupported.is_empty() && result.errors.is_empty() {
                println!("ci lint {}: fully supported", file.display());
            } else {
                for finding in &result.supported {
                    let rewrite = finding.rewrite.as_deref().unwrap_or("(no rewrite)");
                    println!("{}:{} supported -> {}", finding.file, finding.line, rewrite);
                }
                for finding in &result.unsupported {
                    println!("{}:{} UNSUPPORTED: {}", finding.file, finding.line, finding.reason);
                }
                for finding in &result.errors {
                    println!("{}:{} ERROR: {}", finding.file, finding.line, finding.reason);
                }
            }
            if result.errors.is_empty() && result.unsupported.is_empty() {
                CommandOutcome::ok()
            } else {
                CommandOutcome::failed()
            }
        }

        CiCommands::Import { file, json } => {
            let result = import_workflow_file(&file);
            if json {
                return print_json(&serde_json::json!({
                    "file": file.display().to_string(),
                    "flow": result.flow,
                    "errors": result.errors,
                }));
            }
            if let Some(flow_yaml) = result.flow {
                println!("{}", flow_yaml);
            } else {
                println!("Cannot import {}:", file.display());
                for err in &result.errors {
                    println!("  - {}", err);
                }
            }
            if result.errors.is_empty() {
                CommandOutcome::ok()
            } else {
                CommandOutcome::failed()
            }
        }
    }
}

/// A finding from linting a workflow file.
#[derive(Debug, ::serde::Serialize)]
struct LintFinding {
    file: String,
    line: usize,
    reason: String,
    rewrite: Option<String>,
}

/// Result of linting a workflow file.
#[derive(Debug)]
struct LintResult {
    supported: Vec<LintFinding>,
    unsupported: Vec<LintFinding>,
    errors: Vec<LintFinding>,
}

/// Result of importing a workflow file.
#[derive(Debug)]
struct ImportResult {
    flow: Option<String>,
    errors: Vec<String>,
}

/// Lint a GitHub Actions workflow file for constructs forgectl will not run.
fn lint_workflow_file(file: &PathBuf) -> LintResult {
    let content = match std::fs::read_to_string(file) {
        Ok(c) => c,
        Err(e) => {
            return LintResult {
                supported: vec![],
                unsupported: vec![],
                errors: vec![LintFinding {
                    file: file.display().to_string(),
                    line: 0,
                    reason: format!("Failed to read file: {}", e),
                    rewrite: None,
                }],
            };
        }
    };

    let mut supported = Vec::new();
    let mut unsupported = Vec::new();
    let mut errors = Vec::new();

    // Parse as YAML
    let yaml: serde_yaml::Value = match serde_yaml::from_str(&content) {
        Ok(v) => v,
        Err(e) => {
            errors.push(LintFinding {
                file: file.display().to_string(),
                line: e.location().map(|l| l.line()).unwrap_or(0),
                reason: format!("YAML parse error: {}", e),
                rewrite: None,
            });
            return LintResult { supported, unsupported, errors };
        }
    };

    // Check for unsupported top-level keys
    if let Some(jobs) = yaml.get("jobs").and_then(|j| j.as_mapping()) {
        for (job_name, job_value) in jobs {
            if let Some(job_map) = job_value.as_mapping() {
                // Check steps
                if let Some(steps) = job_map.get(&serde_yaml::Value::String("steps".to_string())).and_then(|s| s.as_sequence()) {
                    for (idx, step) in steps.iter().enumerate() {
                        if let Some(step_map) = step.as_mapping() {
                            // Check uses (actions)
                            let uses = step_map.get(&serde_yaml::Value::String("uses".to_string()))
                                .and_then(|u| u.as_str());
                            if let Some(uses) = uses {
                                let line = step_map.get(&serde_yaml::Value::String("uses".to_string()))
                                    .and_then(|v| serde_yaml::from_value::<serde_yaml::Value>(v.clone()).ok())
                                    .and_then(|val| {
                                        let s = val.as_str();
                                        s.map(|_| ())
                                    })
                                    .map(|_| find_line(&content, uses))
                                    .unwrap_or(idx + 1);

                                match action_shim(uses) {
                                    Ok(rewrite) => {
                                        supported.push(LintFinding {
                                            file: file.display().to_string(),
                                            line,
                                            reason: format!("uses: {}", uses),
                                            rewrite: Some(rewrite.join("; ")),
                                        });
                                    }
                                    Err(reason) => {
                                        unsupported.push(LintFinding {
                                            file: file.display().to_string(),
                                            line,
                                            reason: format!("uses: {} — {}", uses, reason),
                                            rewrite: None,
                                        });
                                    }
                                }
                            }

                            // Check if condition
                            if let Some(if_cond) = step_map.get(&serde_yaml::Value::String("if".to_string())).and_then(|i| i.as_str()) {
                                if !if_cond.is_empty() {
                                    unsupported.push(LintFinding {
                                        file: file.display().to_string(),
                                        line: idx + 1,
                                        reason: format!("if: '{}' — condition expressions not supported", if_cond),
                                        rewrite: None,
                                    });
                                }
                            }

                            // Check strategy matrix
                            if let Some(strategy) = step_map.get(&serde_yaml::Value::String("strategy".to_string())) {
                                unsupported.push(LintFinding {
                                    file: file.display().to_string(),
                                    line: idx + 1,
                                    reason: "strategy: matrix and other strategy options not supported".to_string(),
                                    rewrite: None,
                                });
                            }

                            // Check timeout-minutes
                            if let Some(timeout) = step_map.get(&serde_yaml::Value::String("timeout-minutes".to_string())) {
                                let timeout_str = match timeout {
                                    serde_yaml::Value::String(s) => s.clone(),
                                    _ => format!("{:?}", timeout),
                                };
                                unsupported.push(LintFinding {
                                    file: file.display().to_string(),
                                    line: idx + 1,
                                    reason: format!("timeout-minutes: {} — not supported", timeout_str),
                                    rewrite: None,
                                });
                            }

                            // Check services
                            if let Some(services) = step_map.get(&serde_yaml::Value::String("services".to_string())) {
                                unsupported.push(LintFinding {
                                    file: file.display().to_string(),
                                    line: idx + 1,
                                    reason: "services: container services not supported".to_string(),
                                    rewrite: None,
                                });
                            }
                        }
                    }
                }

                // Check runs-on at job level
                if let Some(runs_on) = job_map.get(&serde_yaml::Value::String("runs-on".to_string())) {
                    if let Some(runs_on_str) = runs_on.as_str() {
                        if runs_on_str != "ubuntu-latest" && !runs_on_str.starts_with("self-hosted") {
                            unsupported.push(LintFinding {
                                file: file.display().to_string(),
                                line: 1,
                                reason: format!("runs-on: '{}' — only ubuntu-latest and self-hosted supported", runs_on_str),
                                rewrite: None,
                            });
                        }
                    } else if let Some(arr) = runs_on.as_sequence() {
                        unsupported.push(LintFinding {
                            file: file.display().to_string(),
                            line: 1,
                            reason: format!("runs-on: array not supported — use single label", ),
                            rewrite: None,
                        });
                    }
                }

                // Check needs at job level
                if let Some(needs) = job_map.get(&serde_yaml::Value::String("needs".to_string())) {
                    unsupported.push(LintFinding {
                        file: file.display().to_string(),
                        line: 1,
                        reason: "needs: job dependencies not supported — use step-level needs: in forgectl flows".to_string(),
                        rewrite: None,
                    });
                }
            }
        }
    }

    // Check triggers (on:)
    if let Some(triggers) = yaml.get("on") {
        check_triggers(triggers, &mut unsupported, file.display().to_string());
    }

    // Check for env at top level
    if let Some(env) = yaml.get("env") {
        unsupported.push(LintFinding {
            file: file.display().to_string(),
            line: 1,
            reason: "env: top-level environment variables not supported".to_string(),
            rewrite: None,
        });
    }

    // Check for permissions
    if let Some(perms) = yaml.get("permissions") {
        unsupported.push(LintFinding {
            file: file.display().to_string(),
            line: 1,
            reason: "permissions: not supported".to_string(),
            rewrite: None,
        });
    }

    LintResult { supported, unsupported, errors }
}

/// Import a GitHub Actions workflow file as a forgectl flow.
fn import_workflow_file(file: &PathBuf) -> ImportResult {
    let content = match std::fs::read_to_string(file) {
        Ok(c) => c,
        Err(e) => {
            return ImportResult {
                flow: None,
                errors: vec![format!("Failed to read file: {}", e)],
            };
        }
    };

    // First lint to see if importable
    let lint_result = lint_workflow_file(file);
    if !lint_result.unsupported.is_empty() || !lint_result.errors.is_empty() {
        let mut errors = Vec::new();
        for finding in lint_result.unsupported {
            errors.push(finding.reason);
        }
        for finding in lint_result.errors {
            errors.push(finding.reason);
        }
        return ImportResult { flow: None, errors };
    }

    // Parse as FlowYaml using the existing parser
    let flow_yaml: forge_flow::parse::FlowYaml = match serde_saphyr::from_str(&content) {
        Ok(v) => v,
        Err(e) => {
            return ImportResult {
                flow: None,
                errors: vec![format!("YAML parse error: {}", e)],
            };
        }
    };

    // Convert to Flow
    let flow: forge_flow::types::Flow = match flow_yaml.try_into() {
        Ok(f) => f,
        Err(e) => {
            return ImportResult {
                flow: None,
                errors: vec![format!("Flow conversion error: {}", e)],
            };
        }
    };

    // Serialize to YAML
    let flow_yaml_output = match serde_yaml::to_string(&flow) {
        Ok(y) => y,
        Err(e) => {
            return ImportResult {
                flow: None,
                errors: vec![format!("YAML serialization error: {}", e)],
            };
        }
    };

    ImportResult {
        flow: Some(flow_yaml_output),
        errors: vec![],
    }
}

/// Check triggers for unsupported events
fn check_triggers(triggers: &serde_yaml::Value, unsupported: &mut Vec<LintFinding>, file: String) {
    if let Some(map) = triggers.as_mapping() {
        for (key, value) in map {
            let key_str = key.as_str().unwrap_or("");
            match key_str {
                "push" | "pull_request" | "workflow_dispatch" | "schedule" | "release" => {
                    // Supported triggers
                }
                _ => {
                    unsupported.push(LintFinding {
                        file: file.clone(),
                        line: 1,
                        reason: format!("on.{}: trigger not supported", key_str),
                        rewrite: None,
                    });
                }
            }
            // Check nested config for push/pull_request
            if key_str == "push" || key_str == "pull_request" {
                if let Some(v) = value.as_mapping() {
                    if v.contains_key(&serde_yaml::Value::String("branches".to_string())) {
                        // branches filter not supported in triggers
                        unsupported.push(LintFinding {
                            file: file.clone(),
                            line: 1,
                            reason: format!("on.{}.branches: branch filters not supported", key_str),
                            rewrite: None,
                        });
                    }
                    if v.contains_key(&serde_yaml::Value::String("paths".to_string())) {
                        unsupported.push(LintFinding {
                            file: file.clone(),
                            line: 1,
                            reason: format!("on.{}.paths: path filters not supported", key_str),
                            rewrite: None,
                        });
                    }
                    if v.contains_key(&serde_yaml::Value::String("tags".to_string())) {
                        unsupported.push(LintFinding {
                            file: file.clone(),
                            line: 1,
                            reason: format!("on.{}.tags: tag filters not supported", key_str),
                            rewrite: None,
                        });
                    }
                }
            }
        }
    } else if let Some(seq) = triggers.as_sequence() {
        for item in seq {
            if let Some(s) = item.as_str() {
                match s {
                    "push" | "pull_request" | "workflow_dispatch" | "schedule" | "release" => {}
                    _ => {
                        unsupported.push(LintFinding {
                            file: file.clone(),
                            line: 1,
                            reason: format!("on.{}: trigger not supported", s),
                            rewrite: None,
                        });
                    }
                }
            }
        }
    }
}

/// Find line number of a string in content (approximate)
fn find_line(content: &str, needle: &str) -> usize {
    for (idx, line) in content.lines().enumerate() {
        if line.contains(needle) {
            return idx + 1;
        }
    }
    1
}
