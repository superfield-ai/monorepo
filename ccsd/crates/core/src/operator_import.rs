//! The operator's vault import, `ccsd-ctl vault import` (feature
//! `ccsd-ctl-imports-admin-password`).
//!
//! Owner decision, 6 November 2026: "passwords always come from credential
//! managers. ccsd is our inhouse one." A Postgres server's admin password must
//! be in CCSD before the server's first deploy, because `initdb` gets only a
//! verifier of that vault entry (ADR 0013, step 10) and every admin login goes
//! through the admin role's broker. This module is how an administrator puts
//! it there with a shipped command. Decided from canon, the most conservative
//! reading of the owner decision and ADR 0012 "No other place":
//!
//! * The value is read once, from standard input or, when standard input is a
//!   terminal, from a prompt with echo off (the binary does the prompt). It is
//!   never an argument, a file or an environment variable. An argument that
//!   names a password (`--password`, `--secret`, `--value`, `--material`, and
//!   any of those with `-file`) is refused by its name, and any other unknown
//!   argument is refused by its position, never by its text, so a password
//!   typed as an argument never reaches an error message.
//! * Exactly one line: one trailing newline is dropped, and an empty value, a
//!   second line, a NUL byte or more than [`MAX_SECRET_LEN`] bytes is refused
//!   without showing the value.
//! * The import is the administrator's `VaultImport` under core's own checks.
//!   Without `--replace` it is wire type 70, `VaultImportNew`, which core
//!   refuses with `AlreadyImported` when the path holds an active version, so
//!   a second import never silently replaces a password. `--replace` sends
//!   `VaultImport`, which crypto-erases the previous version.
//! * The vault is created when core answers that there is none, as `melt
//!   init-host` creates it, and the import is sent again once.
//! * The value lives in [`Zeroizing`] buffers in this process and in a
//!   [`SecretBytes`] frame field, whose `Debug` output is `<redacted>`. Nothing
//!   here prints, logs or returns it.

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};
use zeroize::Zeroizing;

/// The longest value accepted, in bytes. A generated password is far shorter.
pub const MAX_SECRET_LEN: usize = 4096;

/// What `ccsd-ctl vault import` stores, from its flags. Never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportArgs {
    /// The vault path, for example `/melt/db/postgres`.
    pub path: String,
    /// The UID the entry is held for: the workload, or the UID that runs
    /// `melt deploy` and `melt init-host` for a Postgres admin role.
    pub owner_uid: u32,
    pub tier: u8,
    /// The provider identity whose broker reads the entry, for example
    /// `melt-pg`.
    pub provider: String,
    /// Replace an active version instead of refusing.
    pub replace: bool,
}

/// Flag names that would carry the value itself. Each is refused by name.
const VALUE_FLAGS: [&str; 4] = ["--password", "--secret", "--value", "--material"];

/// Parses the arguments after `vault import`. An error never contains the text
/// of an argument it did not recognise.
pub fn parse_import_args(args: impl IntoIterator<Item = String>) -> Result<ImportArgs, String> {
    let (mut path, mut owner_uid, mut tier, mut provider) = (None, None, None, None);
    let mut replace = false;
    let mut it = args.into_iter().enumerate();
    while let Some((i, arg)) = it.next() {
        // A flag's name is what precedes `=`, so `--password=x` shows no `x`.
        let name = arg.split('=').next().unwrap_or_default();
        if VALUE_FLAGS
            .iter()
            .any(|f| name == *f || name.strip_suffix("-file") == Some(f))
        {
            return Err(format!(
                "{name} is refused: the value is never an argument, a file or an \
                 environment variable; ccsd-ctl reads it once from standard input \
                 or a terminal prompt"
            ));
        }
        let mut value = |flag: &str| {
            it.next()
                .map(|(_, v)| v)
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--path" => {
                let v = value("--path")?;
                if !v.starts_with('/') {
                    return Err(
                        "--path must be an absolute vault path, such as /melt/db/postgres".into(),
                    );
                }
                path = Some(v);
            }
            "--owner-uid" => {
                let v = value("--owner-uid")?;
                let u: u32 = v
                    .parse()
                    .map_err(|_| "--owner-uid must be a numeric UID".to_string())?;
                if u == 0 {
                    return Err("--owner-uid: an owner is never root (0)".into());
                }
                owner_uid = Some(u);
            }
            "--tier" => {
                let v = value("--tier")?;
                tier = Some(
                    v.parse::<u8>()
                        .map_err(|_| "--tier must be 0, 1 or 2".to_string())?,
                );
            }
            "--provider" => provider = Some(value("--provider")?),
            "--replace" => replace = true,
            _ => {
                return Err(format!(
                    "unknown argument at position {} (not shown, in case it is the \
                     value: ccsd-ctl never takes the value as an argument; it reads \
                     it once from standard input or a terminal prompt)",
                    i + 1
                ))
            }
        }
    }
    Ok(ImportArgs {
        path: path.ok_or("--path is required")?,
        owner_uid: owner_uid.ok_or("--owner-uid is required")?,
        tier: tier.ok_or("--tier is required")?,
        provider: provider.ok_or("--provider is required")?,
        replace,
    })
}

/// Checks what was read and returns the value: one line, with one trailing
/// `\n` (or `\r\n`) dropped. An error never contains the value.
pub fn one_line(mut raw: Zeroizing<Vec<u8>>) -> Result<Zeroizing<Vec<u8>>, String> {
    if raw.last() == Some(&b'\n') {
        raw.pop();
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
    }
    if raw.is_empty() {
        return Err(
            "no value on standard input: ccsd-ctl reads it once from standard \
                    input or a terminal prompt"
                .into(),
        );
    }
    if raw.len() > MAX_SECRET_LEN {
        return Err(format!(
            "the value is longer than {MAX_SECRET_LEN} bytes (not shown)"
        ));
    }
    if raw.contains(&b'\n') || raw.contains(&b'\r') {
        return Err(
            "standard input holds more than one line: ccsd-ctl reads exactly \
                    one value (not shown)"
                .into(),
        );
    }
    if raw.contains(&0) {
        return Err("the value holds a NUL byte (not shown)".into());
    }
    Ok(raw)
}

/// Reads `r` to its end, once, at most [`MAX_SECRET_LEN`] and a newline, and
/// returns the one line it held.
pub fn read_once(r: &mut impl Read) -> Result<Zeroizing<Vec<u8>>, String> {
    // Room for the longest value, its line ending and one byte more, so a
    // longer input is seen without the buffer growing (a grown buffer would
    // leave an unzeroized copy behind).
    let cap = MAX_SECRET_LEN + 3;
    let mut raw = Zeroizing::new(Vec::with_capacity(cap + 64));
    r.take(cap as u64)
        .read_to_end(&mut raw)
        .map_err(|e| format!("cannot read standard input: {e}"))?;
    one_line(raw)
}

/// Why an import did not happen.
#[derive(Debug)]
pub enum ImportFailure {
    /// The socket could not be reached or the reply could not be read.
    Unreachable(String),
    /// Core answered with a refusal or an unexpected message.
    Refused(Box<Message>),
}

/// One request on a new connection to core's socket, and core's reply.
pub fn call(socket: &Path, message: Message, timeout: Duration) -> Result<Message, ImportFailure> {
    let unreachable = |e: String| {
        ImportFailure::Unreachable(format!(
            "cannot reach the ccsd at {}: {e}",
            socket.display()
        ))
    };
    let (op, started) = (message.message_type(), Instant::now());
    let mut stream = UnixStream::connect(socket).map_err(|e| unreachable(e.to_string()))?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(|e| unreachable(e.to_string()))?;
    let mut request_id = [0u8; 16];
    getrandom::fill(&mut request_id).map_err(|e| unreachable(format!("no CSPRNG: {e}")))?;
    write_frame(
        &mut stream,
        &Frame {
            request_id,
            message,
        },
    )
    .map_err(|e| unreachable(e.to_string()))?;
    let reply = read_frame(&mut stream);
    crate::bound_timing::record("core-client", op, started, reply.is_ok());
    let frame = reply.map_err(|e| {
        ImportFailure::Unreachable(format!(
            "the ccsd at {} sent no reply: {e:?}",
            socket.display()
        ))
    })?;
    // A connection refused before core read the request (a peer that is not
    // an --allow-uid) carries an error frame with no request ID of ours.
    if frame.request_id != request_id && !matches!(frame.message, Message::Error(_)) {
        return Err(ImportFailure::Unreachable(format!(
            "the ccsd at {} answered another request",
            socket.display()
        )));
    }
    Ok(frame.message)
}

/// The outcome of a successful import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Imported {
    pub version: u64,
    /// This import created the vault.
    pub created_vault: bool,
}

/// Imports `value` as `a` says, as this process's kernel UID, and creates
/// the vault first when core answers that there is none. Core decides: only
/// an administrator may do either, and without `replace` a path with an
/// active version is refused with `AlreadyImported`.
pub fn import(
    socket: &Path,
    a: &ImportArgs,
    value: Zeroizing<Vec<u8>>,
    timeout: Duration,
) -> Result<Imported, ImportFailure> {
    let message = || {
        if a.replace {
            Message::VaultImport {
                owner_uid: a.owner_uid,
                path: a.path.clone(),
                tier: a.tier,
                provider: a.provider.clone(),
                material: value.to_vec(),
            }
        } else {
            Message::VaultImportNew {
                owner_uid: a.owner_uid,
                path: a.path.clone(),
                tier: a.tier,
                provider: a.provider.clone(),
                material: SecretBytes::new(value.to_vec()),
            }
        }
    };
    let mut created_vault = false;
    let mut reply = call(socket, message(), timeout)?;
    if matches!(&reply, Message::RuntimeRefused { reason, .. } if reason == "Vault(NotInitialized)")
    {
        match call(socket, Message::VaultInit, timeout)? {
            Message::ControlOk => created_vault = true,
            // Another administrator made it in between.
            Message::RuntimeRefused { reason, .. } if reason == "Vault(Exists)" => {}
            other => return Err(ImportFailure::Refused(Box::new(other))),
        }
        reply = call(socket, message(), timeout)?;
    }
    match reply {
        Message::VaultVersion { version } => Ok(Imported {
            version,
            created_vault,
        }),
        other => Err(ImportFailure::Refused(Box::new(other))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Result<ImportArgs, String> {
        parse_import_args(a.iter().map(|s| s.to_string()))
    }

    const OK: [&str; 8] = [
        "--path",
        "/melt/db/postgres",
        "--owner-uid",
        "65532",
        "--tier",
        "1",
        "--provider",
        "melt-pg",
    ];

    #[test]
    fn the_flags_name_path_owner_tier_and_provider_and_replace_is_explicit() {
        let a = args(&OK).unwrap();
        assert_eq!(
            a,
            ImportArgs {
                path: "/melt/db/postgres".into(),
                owner_uid: 65532,
                tier: 1,
                provider: "melt-pg".into(),
                replace: false,
            }
        );
        let mut with = OK.to_vec();
        with.push("--replace");
        assert!(args(&with).unwrap().replace);
        for missing in ["--path", "--owner-uid", "--tier", "--provider"] {
            let i = OK.iter().position(|f| *f == missing).unwrap();
            let mut v = OK.to_vec();
            v.drain(i..i + 2);
            assert!(args(&v).unwrap_err().contains(missing), "{missing}");
        }
        let mut root = OK.to_vec();
        root[3] = "0";
        assert!(args(&root).unwrap_err().contains("root"));
        let mut rel = OK.to_vec();
        rel[1] = "melt/db/postgres";
        assert!(args(&rel).unwrap_err().contains("absolute"));
    }

    #[test]
    fn a_value_given_as_an_argument_is_refused_and_never_shown() {
        const PW: &str = "SYNTHETIC-pw-9f2c";
        for bad in [
            vec!["--password", PW],
            vec![&format!("--password={PW}")[..]],
            vec!["--secret", PW],
            vec!["--value-file", PW],
            vec!["--password-file", PW],
        ] {
            let mut v = OK.to_vec();
            v.extend(bad.iter().copied());
            let e = args(&v).unwrap_err();
            assert!(
                e.contains("is refused") && e.contains("standard input"),
                "{e}"
            );
            assert!(!e.contains(PW), "{e}");
        }
        let mut v = OK.to_vec();
        v.push(PW);
        let e = args(&v).unwrap_err();
        assert!(e.contains("position 9") && !e.contains(PW), "{e}");
    }

    #[test]
    fn exactly_one_line_is_read_and_every_refusal_hides_the_value() {
        let read = |b: &[u8]| read_once(&mut &b[..]);
        assert_eq!(read(b"pw\n").unwrap().as_slice(), b"pw");
        assert_eq!(read(b"pw\r\n").unwrap().as_slice(), b"pw");
        assert_eq!(read(b"pw").unwrap().as_slice(), b"pw");
        for (input, why) in [
            (&b""[..], "no value"),
            (b"\n", "no value"),
            (b"SYNTHETIC\nSYNTHETIC2\n", "more than one line"),
            (b"SYNTHETIC\n\n", "more than one line"),
            (b"SYN\0THETIC", "NUL"),
        ] {
            let e = read(input).unwrap_err();
            assert!(e.contains(why) && !e.contains("SYNTHETIC"), "{e}");
        }
        let long = vec![b'a'; MAX_SECRET_LEN + 1];
        assert!(read(&long).unwrap_err().contains("longer"));
        assert_eq!(
            read(&vec![b'a'; MAX_SECRET_LEN]).unwrap().len(),
            MAX_SECRET_LEN
        );
    }
}
