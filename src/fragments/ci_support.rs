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
                Ok(forge_core::claim_ack::ClaimOutcome::Refused { reason }) => {
                    println!("Refused {task}: {reason}. Not started.");
                    CommandOutcome::refused()
                }
                Err(why) => {
                    eprintln!("Error: {}", why);
                    CommandOutcome::failed()
                }
            }
        }

        NodeCommands::ClaimOwner { action, peers } => {
            let Some(self_node) = node_id_or_refuse(&key_path) else {
                return CommandOutcome::refused();
            };
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation.");
                return CommandOutcome::refused();
            };
            let signer = node::Signer::for_config(config);
            let result = match action {
                ClaimOwnerAction::Show => {
                    match forge_core::claim_owner::read(&store) {
                        Some(c) => println!("epoch {}: owner {}", c.epoch, c.owner),
                        None => println!("No claim owner configured."),
                    }
                    return CommandOutcome::ok();
                }
                ClaimOwnerAction::Set { owner } => {
                    forge_core::claim_owner::configure(&store, &owner, &signer)
                }
                ClaimOwnerAction::Handover { to } => match parse_peers(&peers) {
                    Ok(ps) => {
                        let also: Vec<PathBuf> = ps
                            .iter()
                            .filter(|p| p.node_id == to)
                            .map(|p| p.store.clone())
                            .collect();
                        forge_core::claim_owner::handover(&store, &self_node, &to, &also, &signer)
                    }
                    Err(why) => Err(why),
                },
            };
            match result {
                Ok(c) => {
                    println!("Claim owner is {} in epoch {}.", c.owner, c.epoch);
                    CommandOutcome::ok()
                }
                Err(why) => {
                    println!("Refused: {why}");
                    CommandOutcome::refused()
                }
            }
        }

        NodeCommands::ExecutorTrust { action } => {
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation.");
                return CommandOutcome::refused();
            };
            executor_trust_command(&store, action, &forge_core::node::Signer::for_config(config))
        }

        NodeCommands::Revoke { action } => {
            let Some(store) = config.store_path.clone() else {
                println!("No plan store resolved for this invocation.");
                return CommandOutcome::refused();
            };
            revoke_command(&store, action, &forge_core::node::Signer::for_config(config))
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

    let workflow_source = config.ci_command.layer.describe(config);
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
        workflow_source: Some(&workflow_source),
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
    cache_root: Option<PathBuf>,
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
    let cache_root = args
        .cache_root
        .clone()
        .unwrap_or_else(|| node_root.join("cache"));

    let headroom = forge_ci::capacity::headroom_from_config(config);
    let pessimistic = forge_ci::capacity::pessimistic_from_config(config);
    // Loaded only from the file `FORGECTL_RECEIPT_KEY` names; never created.
    let receipt_key = forge_ci::receipt_producer::node_key(&self_node);
    let request = forge_ci::worker::WorkerRequest {
        plan_store: &store,
        self_node: &self_node,
        agent: &caller.id,
        repo: &repo,
        peers: &peers,
        labels: &labels,
        flowd_socket: &config.flowd_socket.value,
        cache_root: &cache_root,
        slots: args.slots,
        slot_dir: &slot_dir,
        work_root: &work_root,
        log_root: &log_root,
        now,
        receipt_key: receipt_key.as_ref(),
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
        Ok(forge_ci::worker::WorkerOutcome::Refused {
            considered,
            job_id,
            reason,
        }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ran": false,
                        "refused": true,
                        "job_id": job_id,
                        "reason": reason,
                        "considered": considered,
                    })
                );
            } else {
                println!("ci-worker: refused {job_id}: {reason}. Nothing was run.");
            }
            CommandOutcome::refused()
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
    pub cache_root: Option<PathBuf>,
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
    // The one branch for job workflows: only a versioned `mode: scheduled`
    // file with `jobs:` takes it. Every other definition is parsed and run
    // exactly as before.
    let job_workflow = forge_flow::is_job_workflow(&definition);
    let parsed = if job_workflow {
        None
    } else {
        match forge_ci::exec::parse_step_yaml(&definition) {
            Ok(parsed) => Some(parsed),
            Err(why) => {
                eprintln!("{}", why);
                return CommandOutcome::refused();
            }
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
    let cache_root = args
        .cache_root
        .clone()
        .unwrap_or_else(|| node_root.join("cache"));

    let workflow_source = config.ci_command.layer.describe(config);
    let (step_label, result) = match &parsed {
        Some(parsed) => {
            let request = forge_ci::exec::CiExec {
                repo: &repo,
                sha: &args.sha,
                workflow: &parsed.workflow,
                workflow_hash: &parsed.workflow_hash,
                workflow_source: &workflow_source,
                step: &parsed.step,
                image: args.image.as_deref(),
                flowd_socket: &config.flowd_socket.value,
                // `ci-exec` is deliberately stateless and holds no plan (see the
                // refusal above for `--db`) — there is no project id to attach to
                // the run ledger here.
                project: "",
                cache_root: &cache_root,
                log_root: &log_root,
                work_root: &work_root,
                slot_dir: &slot_dir,
                slots: args.slots,
                now,
            };
            (parsed.step.id.clone(), forge_ci::exec::ci_exec(&request))
        }
        None => run_ci_exec_jobs(
            config,
            &definition,
            args,
            &repo,
            &node_root,
            &work_root,
            &slot_dir,
            &cache_root,
            &config.flowd_socket.value,
            now,
        ),
    };

    match result {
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
                        "step": step_label,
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
                    step_label,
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

/// The job workflow arm of `ci-exec`: hands the file text to
/// `forge_ci::job_driver` with a run directory keyed by sha and workflow hash,
/// so a rerun of the same workflow at the same sha resumes it.
#[allow(clippy::too_many_arguments)]
fn run_ci_exec_jobs(
    config: &forge_core::config::Config,
    definition: &str,
    args: &CiExecArgs,
    repo: &std::path::Path,
    node_root: &std::path::Path,
    work_root: &std::path::Path,
    slot_dir: &std::path::Path,
    cache_root: &std::path::Path,
    flowd_socket: &std::path::Path,
    now: u64,
) -> (
    String,
    Result<forge_ci::exec::CiExecResult, String>,
) {
    let hash = forge_ci::job_driver::text_digest(definition);
    let name = forge_flow::parse_job_workflow(definition, &args.step)
        .map(|g| g.name)
        .unwrap_or_else(|_| args.step.clone());
    let run_dir = node_root.join("job-runs").join(format!(
        "{}-{}",
        args.sha
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(12)
            .collect::<String>(),
        &hash[..12]
    ));
    let request = forge_ci::job_driver::JobWorkflowRequest {
        repo,
        sha: &args.sha,
        workflow: &name,
        text: definition,
        workflow_hash: &hash,
        image: args.image.as_deref(),
        flowd_socket,
        project: "",
        cache_root,
        work_root,
        slot_dir,
        slots: args.slots,
        run_dir: &run_dir,
        now,
    };
    let result = forge_ci::job_driver::run_job_workflow(&request);
    record_job_evidence(config, &request, &result);
    (name.clone(), result)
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
            // `ci-disk-reservations-never-released`: the disk a finished run
            // kept reserved for its log goes back when the log does, and this
            // is the command the refusal names — so it has to do it, dry run
            // reporting what it would do.
            let release = |dry_run: bool| {
                let node_root = forge_ci::log::node_root(db.config());
                let disk_dir = node_root.join("capacity").join("disk");
                let stale = if dry_run {
                    forge_ci::capacity::stale_disk_reservations(&disk_dir, &root, now)
                } else {
                    forge_ci::capacity::reconcile_disk_reservations(&disk_dir, &root)
                };
                let verb = if dry_run { "would release" } else { "released" };
                if stale.is_empty() {
                    println!("  no disk reservation to release: every persisted one still has its log");
                } else {
                    for r in &stale {
                        println!("  {} disk reservation {} ({} bytes)", verb, r.run_id, r.disk_bytes);
                    }
                    println!(
                        "  {} {} disk reservation(s), {} bytes",
                        verb,
                        stale.len(),
                        stale.iter().map(|r| r.disk_bytes).sum::<u64>()
                    );
                }
            };
            match forge_ci::log::prune(&root, db, now, dry_run) {
                Ok(report) => {
                    for line in report.lines() {
                        println!("{}", line);
                    }
                    release(dry_run);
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
            let reservations = forge_ci::capacity::persisted_reservations(&disk_dir, now);
            if json {
                return print_json(&serde_json::json!({
                    "reservations": reservations,
                    "release_command": forge_ci::capacity::RELEASE_COMMAND,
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
            // Who holds the disk, one line each, oldest first — and the one
            // command that lets go of a holder whose log is gone.
            let held: u64 = reservations.iter().map(|r| r.disk_bytes).sum();
            println!(
                "persisted disk reservations: {} holding {}B; released by `{}` once a run's log is gone",
                reservations.len(),
                held,
                forge_ci::capacity::RELEASE_COMMAND
            );
            for r in &reservations {
                println!("  {}  {}B  {}s old", r.run_id, r.disk_bytes, r.age_secs);
            }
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

/// `forgectl node executor-trust`: the operator surface over
/// `forge_core::executor_trust`.
fn executor_trust_command(
    store: &std::path::Path,
    action: crate::ExecutorTrustAction,
    signer: &forge_core::node::Signer,
) -> CommandOutcome {
    use crate::ExecutorTrustAction as A;
    use forge_core::executor_trust as et;
    let done = |r: Result<et::TrustPolicy, String>| match r {
        Ok(p) => {
            println!("Executor trust policy is at generation {}.", p.generation);
            CommandOutcome::ok()
        }
        Err(why) => {
            eprintln!("Error: {why}");
            CommandOutcome::failed()
        }
    };
    match action {
        A::Show => {
            match et::read_policy(store) {
                Err(why) => {
                    eprintln!("Error: {why}");
                    return CommandOutcome::failed();
                }
                Ok(None) => println!("No executor trust policy configured; the gate does not ask for receipts."),
                Ok(Some(p)) => {
                    println!("project {} generation {}", p.project_id, p.generation);
                    print_job_evidence_rules(&p);
                    for e in &p.executors {
                        println!("  trusted {} profiles [{}]", e.key_id, e.allowed_profiles.join(", "));
                    }
                    for r in &p.revoked {
                        println!("  revoked {} ({})", r.key_id, r.reason);
                    }
                }
            }
            CommandOutcome::ok()
        }
        A::Trust { project, key_id, public_key, profiles } => done(et::trust_executor(
            store,
            &project,
            forge_flowd_protocol::TrustedExecutor { key_id, public_key, allowed_profiles: profiles },
            signer,
        )),
        A::Revoke { key_id, reason } => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            done(et::revoke_executor(store, &key_id, &reason, now, signer))
        }
        A::Bind { policy_version, manifest_digest, freshness_secs } => done(et::set_bindings(
            store,
            &policy_version,
            &manifest_digest,
            freshness_secs,
            signer,
        )),
        A::SetJobEvidence { allow_cache_reuse, cache_max_age_secs, allow_skipped } => {
            set_job_evidence_rules(store, allow_cache_reuse, cache_max_age_secs, allow_skipped, signer)
        }
        A::Record { node, authorities, generation, proof } => {
            match et::record_node(store, &node, authorities, generation, &proof, signer) {
                Ok(e) => {
                    println!("Recorded {}: generation {}.", e.node, e.acknowledged_generation);
                    CommandOutcome::ok()
                }
                Err(why) => {
                    eprintln!("Error: {why}");
                    CommandOutcome::failed()
                }
            }
        }
        A::Fleet => {
            let c = match et::coverage(store) {
                Ok(c) => c,
                Err(why) => {
                    eprintln!("Error: {why}");
                    return CommandOutcome::failed();
                }
            };
            println!("policy generation {}", c.generation);
            for (id, standing, entry) in &c.nodes {
                let label = match standing {
                    et::NodeStanding::Current => "current",
                    et::NodeStanding::Behind => "behind",
                    et::NodeStanding::Unknown => "unknown (not heard from)",
                };
                let ack = entry.as_ref().map(|e| e.acknowledged_generation).unwrap_or(0);
                println!("  {id}: {label} ack {ack}");
            }
            if !c.complete() {
                println!("coverage incomplete");
            }
            CommandOutcome::ok()
        }
    }
}
