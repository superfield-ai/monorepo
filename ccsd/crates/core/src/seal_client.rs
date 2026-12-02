//! The client of core's seal messages (ADR 0029, wire types 180 to 183).
//!
//! `ccsd-ctl seal ...` is the administrator's command. It acts as the caller's
//! own kernel UID and sends no key. A quorum bundle is a file the approvers'
//! signatures were joined into elsewhere.

use ccsd_protocol::seal_wire as w;
use ccsd_protocol::Message;

use crate::provider_client::{ProviderClient, WireError};

impl ProviderClient {
    /// Runs one step. `bundle` is empty for a plain administrator call.
    pub fn seal_run(&self, run: w::SealRunWire) -> Result<w::SealResultWire, WireError> {
        match self.call(Message::SealRun { run })? {
            Message::SealResult { result } => Ok(result),
            _ => Err(WireError::Unexpected),
        }
    }

    /// The request and payload the approvers sign.
    pub fn seal_quorum_request(
        &self,
        request: w::SealQuorumRequestWire,
    ) -> Result<(Vec<u8>, Vec<u8>), WireError> {
        match self.call(Message::SealQuorumRequest { request })? {
            Message::SealQuorumReply { request, payload } => Ok((request, payload)),
            _ => Err(WireError::Unexpected),
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The `name value` lines `ccsd-ctl seal ...` prints. No key or secret.
pub fn display_result(r: &w::SealResultWire) -> String {
    if r.op == w::SEAL_OP_ERASE_RETIRED {
        return "erased retired seal\n".to_string();
    }
    format!(
        "migrated entries {}\nfrom {} epoch {}\nto {} epoch {}\nvault_counter {}\nmanifest_hash {}\n",
        r.entries_rewrapped,
        r.from_profile,
        r.from_epoch,
        r.to_profile,
        r.to_epoch,
        r.vault_counter,
        hex(&r.manifest_hash)
    )
}

/// Why a `seal` command did not finish: a usage error, or core's refusal.
#[derive(Debug)]
pub enum CommandError {
    Usage(String),
    Core(String),
}

fn usage(s: impl Into<String>) -> CommandError {
    CommandError::Usage(s.into())
}

/// The step a command names: `migrate SOCKET`, `rotate-kek` or `erase-retired`.
fn step(verb: &str, it: &mut std::vec::IntoIter<String>) -> Result<(u8, u8, String), CommandError> {
    match verb {
        "migrate" => {
            let socket = it
                .next()
                .ok_or_else(|| usage("a seal service SOCKET is required"))?;
            Ok((w::SEAL_OP_MIGRATE, w::SEAL_TARGET_OPERATOR, socket))
        }
        "rotate-kek" => Ok((w::SEAL_OP_MIGRATE, w::SEAL_TARGET_ROTATE_KEK, String::new())),
        "erase-retired" => Ok((w::SEAL_OP_ERASE_RETIRED, 0, String::new())),
        other => Err(usage(format!("unknown seal command {other:?}"))),
    }
}

/// `--flag value` pairs after the positional arguments.
fn flags(
    it: &mut std::vec::IntoIter<String>,
    known: &[&str],
) -> Result<Vec<(String, String)>, CommandError> {
    let mut out: Vec<(String, String)> = Vec::new();
    while let Some(flag) = it.next() {
        if !known.contains(&flag.as_str()) || out.iter().any(|(f, _)| *f == flag) {
            return Err(usage(format!("unexpected argument {flag:?}")));
        }
        let v = it
            .next()
            .ok_or_else(|| usage(format!("{flag} needs a value")))?;
        out.push((flag, v));
    }
    Ok(out)
}

fn get(f: &[(String, String)], name: &str) -> Option<String> {
    f.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

/// One `ccsd-ctl seal` command. `args` is everything after `seal`. Returns the
/// text to print. In team mode a plain call is refused by core with
/// `QuorumRequired`: `seal request ...` makes the request the approvers sign,
/// and `--bundle FILE` runs the step their bundle names.
pub fn command(socket: &std::path::Path, args: Vec<String>) -> Result<String, CommandError> {
    use crate::team_client::{wire_text, write_request_files};
    let client = ProviderClient::operator(socket);
    let mut it = args.into_iter();
    let verb = it
        .next()
        .ok_or_else(|| usage("a seal command is required"))?;
    let core = |what: &str, e| CommandError::Core(wire_text(what, e));
    if verb == "request" {
        let kind = it
            .next()
            .ok_or_else(|| usage("migrate, rotate-kek or erase-retired is required"))?;
        let (op, target, sock) = step(&kind, &mut it)?;
        let f = flags(&mut it, &["--out-dir", "--validity-secs"])?;
        let dir = get(&f, "--out-dir").ok_or_else(|| usage("--out-dir is required"))?;
        let validity_secs = match get(&f, "--validity-secs") {
            Some(v) => v
                .parse::<u64>()
                .map_err(|_| usage(format!("--validity-secs must be a number, got {v:?}")))?,
            None => 300,
        };
        let (request, payload) = client
            .seal_quorum_request(w::SealQuorumRequestWire {
                op,
                target,
                socket: sock,
                validity_secs,
            })
            .map_err(|e| core("seal request", e))?;
        let lines = write_request_files(std::path::Path::new(&dir), &request, &payload)
            .map_err(CommandError::Core)?;
        return Ok(lines.join("\n") + "\n");
    }
    let (op, target, sock) = step(&verb, &mut it)?;
    let f = flags(&mut it, &["--bundle"])?;
    let bundle = match get(&f, "--bundle") {
        Some(file) => {
            let b = std::fs::read(&file).map_err(|e| usage(format!("cannot read {file}: {e}")))?;
            if b.is_empty() || b.len() > w::MAX_SEAL_BLOB {
                return Err(usage(format!("{file} is not a bundle")));
            }
            b
        }
        None => Vec::new(),
    };
    let r = client
        .seal_run(w::SealRunWire {
            op,
            target,
            socket: sock,
            bundle,
        })
        .map_err(|e| core(&format!("seal {verb}"), e))?;
    Ok(display_result(&r))
}

/// `ccsd-ctl seal-service SERVICE_SOCKET stage|status|promote|erase-retired`:
/// the operator's steps of the seal service's own KEK rotation (ADR 0037).
/// They talk to the service, not to core, and act as the caller's kernel UID.
/// No key is sent or printed.
pub fn service_command(
    service_socket: &std::path::Path,
    verb: &str,
) -> Result<String, CommandError> {
    service_command_with(service_socket, verb, Vec::new())
}

/// The peer `seal-service` expects (ADR 0038) from `--service-uid UID`,
/// `--service-key HEX64` and `--hardened`. No flag is the one-UID setup. A key
/// needs the UID too, and `--hardened` needs both.
pub fn service_peer(args: Vec<String>) -> Result<crate::operator_seal::SealPeer, CommandError> {
    use crate::operator_seal::SealPeer;
    let mut it = args.into_iter();
    let mut f = Vec::new();
    let mut hardened = false;
    while let Some(a) = it.next() {
        if a == "--hardened" && !hardened {
            hardened = true;
            continue;
        }
        let rest: Vec<String> = std::iter::once(a).chain(it.by_ref().take(1)).collect();
        f.extend(flags(
            &mut rest.into_iter(),
            &["--service-uid", "--service-key"],
        )?);
    }
    let uid = get(&f, "--service-uid");
    let key = get(&f, "--service-key");
    if hardened && (uid.is_none() || key.is_none()) {
        return Err(usage(
            "hardened seal-service needs --service-uid and --service-key",
        ));
    }
    if uid.is_none() && key.is_some() {
        return Err(usage("--service-key needs --service-uid"));
    }
    let uid = match uid {
        Some(u) => u
            .parse::<u32>()
            .map_err(|_| usage(format!("--service-uid: invalid UID {u:?}")))?,
        None => SealPeer::own().uid,
    };
    let key = match key {
        Some(k) => {
            let bad = || usage("--service-key must be 64 hex digits");
            if k.len() != 64 || !k.is_ascii() {
                return Err(bad());
            }
            let mut out = [0u8; 32];
            for (i, b) in out.iter_mut().enumerate() {
                *b = u8::from_str_radix(&k[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
            }
            Some(out)
        }
        None => None,
    };
    Ok(SealPeer { uid, key })
}

/// As [`service_command`], with the service's flags (see [`service_peer`]).
pub fn service_command_with(
    service_socket: &std::path::Path,
    verb: &str,
    flag_args: Vec<String>,
) -> Result<String, CommandError> {
    use crate::operator_seal::ServiceAdmin;
    let peer = service_peer(flag_args)?;
    #[cfg(feature = "test-defeat-seal-peer-check")]
    let admin = if std::env::var_os("CCSD_CTL_DEFEAT_SEAL_PEER_CHECK").is_some() {
        ServiceAdmin::defeat_peer_check(service_socket, peer)
    } else {
        ServiceAdmin::unix_peer(service_socket, peer)
    };
    #[cfg(not(feature = "test-defeat-seal-peer-check"))]
    let admin = ServiceAdmin::unix_peer(service_socket, peer);
    let svc = |what: &str, e| CommandError::Core(format!("seal-service {what}: {e:?}"));
    match verb {
        "stage" => {
            let epoch = admin.stage().map_err(|e| svc("stage", e))?;
            Ok(format!("staged epoch {epoch}\n"))
        }
        "status" => {
            let st = admin.status().map_err(|e| svc("status", e))?;
            Ok(format!(
                "current_epoch {}\nstaged_epoch {}\nretired_waiting {}\nunrevoked_instances {}\nwaiting_instances {}\n",
                st.current_epoch,
                st.staged_epoch,
                st.retired_waiting,
                st.unrevoked_instances,
                st.waiting_instances
            ))
        }
        "promote" => {
            let st = admin.status().map_err(|e| svc("promote", e))?;
            if st.staged_epoch == 0 {
                return Err(svc("promote", crate::seal::SealError::RotationState));
            }
            admin
                .promote(st.staged_epoch)
                .map_err(|e| svc("promote", e))?;
            Ok(format!("promoted epoch {}\n", st.staged_epoch))
        }
        "erase-retired" => {
            let erased = admin.erase_retired().map_err(|e| svc("erase-retired", e))?;
            Ok(if erased {
                "erased retired service KEK\n".to_string()
            } else {
                "no retired service KEK\n".to_string()
            })
        }
        other => Err(usage(format!("unknown seal-service command {other:?}"))),
    }
}
