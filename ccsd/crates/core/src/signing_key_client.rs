//! The operator's `ccsd-ctl signing-key` commands (ADR 0040): create, import,
//! public and delete, over core's socket as this process's kernel UID. Core
//! decides every call.
//!
//! An imported key is read once from standard input, as binary PKCS#8 DER. It
//! is never an argument, a file or an environment variable, a terminal is
//! refused, and an argument the command does not know is named by its position,
//! never by its text. The bytes live in a zeroizing buffer and a
//! [`SecretBytes`] frame field. Nothing here prints or returns them.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ccsd_protocol::{ErrorCode, KeyId, Message, SecretBytes, PUBLIC_KEY_LEN};
use zeroize::Zeroizing;

use crate::operator_import::{call, ImportFailure};
use crate::signing_keys::{public_key_pem, MAX_PKCS8_LEN, TIER};

const USAGE: &str = "signing-key create|import --name NAME --owner-uid UID [--tier 1] | \
                     signing-key public --name NAME --out FILE | signing-key delete --name NAME";

/// Why a command did not finish.
#[derive(Debug)]
pub enum CommandError {
    /// The command line or standard input is wrong. Nothing was sent.
    Usage(String),
    /// Core could not be reached, refused, or a file could not be written.
    Core(String),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Flags {
    name: String,
    owner_uid: Option<u32>,
    tier: Option<u8>,
    out: Option<PathBuf>,
}

fn parse(verb: &str, args: impl IntoIterator<Item = String>) -> Result<Flags, String> {
    let allowed: &[&str] = match verb {
        "create" | "import" => &["--name", "--owner-uid", "--tier"],
        "public" => &["--name", "--out"],
        "delete" => &["--name"],
        _ => return Err(format!("unknown signing-key command; {USAGE}")),
    };
    let mut flags = Flags::default();
    let mut name = None;
    let mut it = args.into_iter().enumerate();
    while let Some((i, arg)) = it.next() {
        if !allowed.contains(&arg.as_str()) {
            return Err(format!(
                "unknown argument at position {} (not shown, in case it is a key: a key is \
                 read from standard input only); {USAGE}",
                i + 1
            ));
        }
        let value = it
            .next()
            .map(|(_, v)| v)
            .ok_or_else(|| format!("{arg} needs a value"))?;
        match arg.as_str() {
            "--name" => name = Some(value),
            "--owner-uid" => {
                let uid: u32 = value
                    .parse()
                    .map_err(|_| "--owner-uid must be a numeric UID".to_string())?;
                if uid == 0 {
                    return Err("--owner-uid: an owner is never root (0)".into());
                }
                flags.owner_uid = Some(uid);
            }
            "--tier" => {
                flags.tier = Some(
                    value
                        .parse()
                        .map_err(|_| "--tier must be 0, 1 or 2".to_string())?,
                )
            }
            _ => flags.out = Some(PathBuf::from(value)),
        }
    }
    flags.name = name.ok_or("--name is required")?;
    if matches!(verb, "create" | "import") && flags.owner_uid.is_none() {
        return Err("--owner-uid is required".into());
    }
    if verb == "public" && flags.out.is_none() {
        return Err("--out is required".into());
    }
    Ok(flags)
}

/// Reads standard input to its end, once. The buffer never grows, so no
/// unzeroized copy is left behind.
fn read_key(r: &mut impl Read) -> Result<Zeroizing<Vec<u8>>, String> {
    let cap = MAX_PKCS8_LEN + 1;
    let mut raw = Zeroizing::new(Vec::with_capacity(cap + 64));
    r.take(cap as u64)
        .read_to_end(&mut raw)
        .map_err(|e| format!("cannot read standard input: {e}"))?;
    if raw.is_empty() {
        return Err("no key on standard input: send one PKCS#8 DER P-256 private key".into());
    }
    if raw.len() > MAX_PKCS8_LEN {
        return Err(format!(
            "standard input is longer than {MAX_PKCS8_LEN} bytes (not shown)"
        ));
    }
    Ok(raw)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn send(socket: &Path, message: Message, timeout: Duration) -> Result<Message, CommandError> {
    call(socket, message, timeout).map_err(|e| match e {
        ImportFailure::Unreachable(e) => CommandError::Core(e),
        ImportFailure::Refused(reply) => refused(socket, *reply),
    })
}

fn refused(socket: &Path, reply: Message) -> CommandError {
    let at = socket.display();
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    CommandError::Core(match reply {
        Message::Error(ErrorCode::Unauthorized) => {
            format!("refused: UID {uid} is not an --allow-uid of the ccsd at {at}")
        }
        Message::Error(ErrorCode::Unavailable) => {
            format!("refused: the ccsd at {at} has no store; start it with --store")
        }
        Message::RuntimeRefused { reason, .. } if reason == "Unauthorized" => format!(
            "refused by the ccsd at {at}: Unauthorized. UID {uid} may not do this: an \
             --admin may, and the key's owner may read its public key"
        ),
        Message::RuntimeRefused { reason, .. }
            if reason == "SigningKey(Tier2SigningCeremonyMissing)" =>
        {
            format!(
                "refused by the ccsd at {at}: {reason}. A Tier 2 code-signing key needs a \
                 Tier 2 signing ceremony, which CCSD does not have"
            )
        }
        Message::RuntimeRefused { reason, .. } => format!("refused by the ccsd at {at}: {reason}"),
        other => format!(
            "the ccsd at {at} sent an unexpected reply, message type {}",
            other.message_type()
        ),
    })
}

fn key_info(socket: &Path, reply: Message) -> Result<(KeyId, [u8; PUBLIC_KEY_LEN]), CommandError> {
    match reply {
        Message::KeyInfo { key_id, public_key } => Ok((key_id, public_key)),
        other => Err(refused(socket, other)),
    }
}

fn lines(id: &KeyId, public: &[u8; PUBLIC_KEY_LEN]) -> String {
    format!("key_id {}\npublic_key {}\n", hex(id), hex(public))
}

/// Writes the PEM public key to `file`, which must not exist.
fn write_new(file: &Path, pem: &str) -> Result<(), CommandError> {
    let fail = |e: std::io::Error| {
        CommandError::Core(format!("signing-key public --out {}: {e}", file.display()))
    };
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
        .map_err(fail)?;
    f.write_all(pem.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(fail)
}

/// Runs `signing-key VERB ARGS`. `input` is standard input, and
/// `input_is_terminal` refuses an import typed at a terminal. Returns what to
/// print: public values only.
pub fn command(
    socket: &Path,
    verb: &str,
    args: impl IntoIterator<Item = String>,
    input: &mut impl Read,
    input_is_terminal: bool,
    timeout: Duration,
) -> Result<String, CommandError> {
    let flags = parse(verb, args).map_err(CommandError::Usage)?;
    let name = flags.name.clone();
    match verb {
        "create" | "import" => {
            let owner_uid = flags.owner_uid.expect("checked");
            let tier = flags.tier.unwrap_or(TIER);
            let key = if verb == "import" {
                if input_is_terminal {
                    return Err(CommandError::Usage(
                        "signing-key import reads a binary key from a pipe, never from a \
                         terminal"
                            .into(),
                    ));
                }
                Some(read_key(input).map_err(CommandError::Usage)?)
            } else {
                None
            };
            let message = || match &key {
                None => Message::SigningKeyCreate {
                    name: name.clone(),
                    owner_uid,
                    tier,
                },
                Some(der) => Message::SigningKeyImport {
                    name: name.clone(),
                    owner_uid,
                    tier,
                    key: SecretBytes::new(der.to_vec()),
                },
            };
            let mut reply = send(socket, message(), timeout)?;
            // As `vault import`: the vault is created when there is none.
            if matches!(&reply, Message::RuntimeRefused { reason, .. }
                if reason == "Vault(NotInitialized)")
            {
                match send(socket, Message::VaultInit, timeout)? {
                    Message::ControlOk => {}
                    Message::RuntimeRefused { reason, .. } if reason == "Vault(Exists)" => {}
                    other => return Err(refused(socket, other)),
                }
                reply = send(socket, message(), timeout)?;
            }
            let (id, public) = key_info(socket, reply)?;
            Ok(lines(&id, &public))
        }
        "public" => {
            let out = flags.out.expect("checked");
            let reply = send(socket, Message::SigningKeyPublic { name }, timeout)?;
            let (id, public) = key_info(socket, reply)?;
            let pem = public_key_pem(&public)
                .ok_or_else(|| CommandError::Core("core sent no P-256 public key".into()))?;
            write_new(&out, &pem)?;
            Ok(lines(&id, &public))
        }
        _ => match send(socket, Message::SigningKeyDelete { name }, timeout)? {
            Message::ControlOk => Ok(format!("deleted signing key {}\n", flags.name)),
            other => Err(refused(socket, other)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(verb: &str, a: &[&str]) -> Result<Flags, String> {
        parse(verb, a.iter().map(|s| s.to_string()))
    }

    #[test]
    fn each_verb_takes_its_own_flags_and_a_stray_argument_is_never_shown() {
        let ok = args("create", &["--name", "web", "--owner-uid", "1000"]).unwrap();
        assert_eq!(
            (ok.name.as_str(), ok.owner_uid, ok.tier),
            ("web", Some(1000), None)
        );
        assert!(args("import", &["--name", "web"])
            .unwrap_err()
            .contains("--owner-uid"));
        assert!(args("create", &["--name", "web", "--owner-uid", "0"])
            .unwrap_err()
            .contains("root"));
        assert!(args("public", &["--name", "web"])
            .unwrap_err()
            .contains("--out"));
        assert!(args("delete", &[]).unwrap_err().contains("--name"));
        for bad in [
            &["--key", "SYNTHETIC"][..],
            &["--key-file", "SYNTHETIC"],
            &["SYNTHETIC"],
            &["--key=SYNTHETIC"],
        ] {
            let e = args("import", bad).unwrap_err();
            assert!(e.contains("position 1") && !e.contains("SYNTHETIC"), "{e}");
        }
    }

    #[test]
    fn standard_input_is_read_once_within_its_bound() {
        assert_eq!(read_key(&mut &b"\x30\n\x00"[..]).unwrap().len(), 3);
        assert!(read_key(&mut &b""[..]).unwrap_err().contains("no key"));
        let long = vec![7u8; MAX_PKCS8_LEN + 1];
        assert!(read_key(&mut &long[..]).unwrap_err().contains("longer"));
    }
}
