//! The operator's two commands that take a value: `ccsd-ctl vault import`
//! (feature `ccsd-ctl-imports-admin-password`) and `ccsd-ctl secret store`
//! (feature `ccsd-ctl-secret-store-from-stdin`).
//!
//! # `vault import`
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
//!
//! # `secret store`
//!
//! It sends the administrator's `SecretStore` (ADR 0012, "Store"), wire type
//! 58, for a static secret that its owner UID takes with `SecretRelease`. The
//! value follows the rules above with one difference: it is read to its end of
//! input ([`read_all`]), at most [`MAX_STATIC_SECRET_LEN`] bytes, interior
//! newlines kept, because a PEM key or a key file has several lines. From a
//! pipe the binary hands [`read_all`] file descriptor 0 itself, because std's
//! buffered standard input keeps a copy that nothing zeroizes. At a terminal it
//! hands it what is typed up to Ctrl-D (`programs/ccsd_ctl/secret_prompt.rs`).
//! Encoding the frame (`ccsd_protocol`) still makes copies that are freed
//! without being zeroized.

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};
use zeroize::Zeroizing;

/// The longest value of one line that is accepted, in bytes. A generated
/// password is far shorter.
pub const MAX_SECRET_LEN: usize = 4096;

/// The longest value `secret store` takes from a pipe, in bytes: what core's
/// vault holds, which is also the protocol's longest byte string.
pub const MAX_STATIC_SECRET_LEN: usize = crate::vault::MAX_SECRET_LEN;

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

/// What `ccsd-ctl secret store` stores, from its flags. Never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreArgs {
    /// The secret's path, which its owner names in `SecretRelease`.
    pub path: String,
    /// The UID of the workload that will consume it.
    pub owner_uid: u32,
}

/// Flag names that would carry the value itself. Each is refused by name.
const VALUE_FLAGS: [&str; 4] = ["--password", "--secret", "--value", "--material"];

/// Refuses a flag that would carry the value, by its name alone.
fn refuse_value_flag(arg: &str) -> Result<(), String> {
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
    Ok(())
}

/// The refusal of an argument at zero-based index `i`. Never its text.
fn unknown_argument(i: usize) -> String {
    format!(
        "unknown argument at position {} (not shown, in case it is the \
         value: ccsd-ctl never takes the value as an argument; it reads \
         it once from standard input or a terminal prompt)",
        i + 1
    )
}

fn absolute_path(v: String) -> Result<String, String> {
    if !v.starts_with('/') {
        return Err("--path must be an absolute vault path, such as /melt/db/postgres".into());
    }
    Ok(v)
}

fn owner(v: &str) -> Result<u32, String> {
    let u: u32 = v
        .parse()
        .map_err(|_| "--owner-uid must be a numeric UID".to_string())?;
    if u == 0 {
        return Err("--owner-uid: an owner is never root (0)".into());
    }
    Ok(u)
}

/// Parses the arguments after `vault import`. An error never contains the text
/// of an argument it did not recognise.
pub fn parse_import_args(args: impl IntoIterator<Item = String>) -> Result<ImportArgs, String> {
    let (mut path, mut owner_uid, mut tier, mut provider) = (None, None, None, None);
    let mut replace = false;
    let mut it = args.into_iter().enumerate();
    while let Some((i, arg)) = it.next() {
        refuse_value_flag(&arg)?;
        let mut value = |flag: &str| {
            it.next()
                .map(|(_, v)| v)
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--path" => path = Some(absolute_path(value("--path")?)?),
            "--owner-uid" => owner_uid = Some(owner(&value("--owner-uid")?)?),
            "--tier" => {
                let v = value("--tier")?;
                tier = Some(
                    v.parse::<u8>()
                        .map_err(|_| "--tier must be 0, 1 or 2".to_string())?,
                );
            }
            "--provider" => provider = Some(value("--provider")?),
            "--replace" => replace = true,
            _ => return Err(unknown_argument(i)),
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

/// Parses the arguments after `secret store`. An error never contains the text
/// of an argument it did not recognise.
pub fn parse_store_args(args: impl IntoIterator<Item = String>) -> Result<StoreArgs, String> {
    let (mut path, mut owner_uid) = (None, None);
    let mut it = args.into_iter().enumerate();
    while let Some((i, arg)) = it.next() {
        refuse_value_flag(&arg)?;
        let mut value = |flag: &str| {
            it.next()
                .map(|(_, v)| v)
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--path" => path = Some(absolute_path(value("--path")?)?),
            "--owner-uid" => owner_uid = Some(owner(&value("--owner-uid")?)?),
            _ => return Err(unknown_argument(i)),
        }
    }
    Ok(StoreArgs {
        path: path.ok_or("--path is required")?,
        owner_uid: owner_uid.ok_or("--owner-uid is required")?,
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

/// Reads `r` to its end, once, at most `max` bytes and a line ending, and
/// returns the value with its interior newlines and one trailing `\n` (or
/// `\r\n`) dropped. An empty value, a longer one and a NUL byte are refused. An
/// error never contains the value.
pub fn read_all(r: &mut impl Read, max: usize) -> Result<Zeroizing<Vec<u8>>, String> {
    // As in `read_once`: a longer input is seen without the buffer growing.
    let cap = max + 3;
    let mut raw = Zeroizing::new(Vec::with_capacity(cap + 64));
    r.take(cap as u64)
        .read_to_end(&mut raw)
        .map_err(|e| format!("cannot read standard input: {e}"))?;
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
    if raw.len() > max {
        return Err(format!("the value is longer than {max} bytes (not shown)"));
    }
    if raw.contains(&0) {
        return Err("the value holds a NUL byte (not shown)".into());
    }
    Ok(raw)
}

/// Why an import or a store did not happen.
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

/// The outcome of a successful import or store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Imported {
    pub version: u64,
    /// This call created the vault.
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
    new_version(socket, message, timeout)
}

/// Stores `value` as a new version of the static secret `a` names, as this
/// process's kernel UID, and creates the vault first when core answers that
/// there is none. Core decides: only an administrator may do either, and a
/// path that holds a broker's entry is refused.
pub fn store(
    socket: &Path,
    a: &StoreArgs,
    value: Zeroizing<Vec<u8>>,
    timeout: Duration,
) -> Result<Imported, ImportFailure> {
    let message = || Message::SecretStore {
        owner_uid: a.owner_uid,
        path: a.path.clone(),
        secret: SecretBytes::new(value.to_vec()),
    };
    new_version(socket, message, timeout)
}

/// Sends `message()` and returns the version it made. When core answers that
/// there is no vault, creates it and sends `message()` once more.
fn new_version(
    socket: &Path,
    message: impl Fn() -> Message,
    timeout: Duration,
) -> Result<Imported, ImportFailure> {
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

    /// A synthetic value of `len` bytes with a newline every 64th byte.
    fn lines(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| if i % 64 == 63 { b'\n' } else { b'S' })
            .collect()
    }

    // No assertion below formats a value that was read.
    #[test]
    fn the_whole_input_is_read_at_65536_bytes_and_refused_at_65537() {
        assert_eq!(MAX_STATIC_SECRET_LEN, 65_536);
        let read = |b: &[u8]| read_all(&mut &b[..], MAX_STATIC_SECRET_LEN);
        let mut longest = lines(MAX_STATIC_SECRET_LEN);
        // The last byte is not a newline, so only an added ending is dropped.
        *longest.last_mut().unwrap() = b'Z';
        for ending in [&b""[..], b"\n", b"\r\n"] {
            let input = [&longest[..], ending].concat();
            let Ok(got) = read(&input) else {
                panic!("65536 bytes are refused");
            };
            assert!(got.as_slice() == longest, "the bytes differ (not shown)");
            // The buffer never grew, so no copy was left behind.
            assert_eq!(got.capacity(), MAX_STATIC_SECRET_LEN + 3 + 64);
        }
        let over = lines(MAX_STATIC_SECRET_LEN + 1);
        for input in [
            over.clone(),
            [&over[..], b"\n"].concat(),
            [&over[..], b"\r\n"].concat(),
            // Cut short by the reader, with a line ending where the cut falls.
            [&longest[..], b"S\r\n", &lines(200_000)[..]].concat(),
            [&longest[..], b"\n\n\n", &lines(200_000)[..]].concat(),
        ] {
            let Err(e) = read(&input) else {
                panic!("a longer input is taken");
            };
            assert_eq!(e, "the value is longer than 65536 bytes (not shown)");
        }
    }

    #[test]
    fn the_whole_input_keeps_inner_newlines_and_refusals_name_the_fault() {
        let read = |b: &[u8]| read_all(&mut &b[..], MAX_STATIC_SECRET_LEN);
        for (input, want) in [
            (&b"S1\nS2\r\nS3\n"[..], &b"S1\nS2\r\nS3"[..]),
            (b"S1\n\n", b"S1\n"),
            (b"S1\r\n", b"S1"),
            (b"S1\r", b"S1\r"),
            (b"S1", b"S1"),
        ] {
            let Ok(got) = read(input) else {
                panic!("an input is refused");
            };
            assert!(got.as_slice() == want, "the bytes differ (not shown)");
        }
        for (input, why) in [
            (&b""[..], "no value"),
            (b"\n", "no value"),
            (b"\r\n", "no value"),
            (b"SYNTHETIC\nSYN\0THETIC\n", "NUL"),
        ] {
            let Err(e) = read(input) else {
                panic!("not refused: {why}");
            };
            assert!(e.contains(why) && !e.contains("SYNTHETIC"), "{why}");
        }
    }

    #[test]
    fn secret_store_takes_a_path_and_an_owner_and_never_a_value() {
        const PW: &str = "SYNTHETIC-pw-4b1e";
        const OK: [&str; 4] = ["--path", "/app/key", "--owner-uid", "65532"];
        let args = |a: &[&str]| parse_store_args(a.iter().map(|s| s.to_string()));
        assert_eq!(
            args(&OK).unwrap(),
            StoreArgs {
                path: "/app/key".into(),
                owner_uid: 65532,
            }
        );
        assert!(args(&OK[2..]).unwrap_err().contains("--path"));
        assert!(args(&OK[..2]).unwrap_err().contains("--owner-uid"));
        let with = |extra: &[&str]| args(&[&OK[..], extra].concat()).unwrap_err();
        for flag in VALUE_FLAGS {
            for bad in [
                vec![flag.to_string(), PW.into()],
                vec![format!("{flag}={PW}")],
                vec![format!("{flag}-file"), PW.into()],
            ] {
                let bad: Vec<&str> = bad.iter().map(String::as_str).collect();
                let e = with(&bad);
                assert!(e.starts_with(flag) && e.contains("is refused"), "{flag}");
                assert!(!e.contains(PW), "{flag}");
            }
        }
        // A flag of `vault import` alone is unknown here.
        for bad in [PW, "--replace", "--tier"] {
            let e = with(&[bad]);
            assert!(e.contains("position 5") && !e.contains(bad), "{bad}");
        }
    }
}
