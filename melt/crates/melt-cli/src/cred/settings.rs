//! The project's CCSD settings file, which `melt cred` reads before it calls a CCSD program.
//!
//! Every key is optional, and an absent one fills nothing. The file holds no secret and has no key for one. A file
//! another user could write could point a command at a false core, so [`read`] takes only a regular file of this user
//! or root that group and other cannot write. Those checks run on the opened file, never on its path.
//!
//! Every refusal names the file, and the key when there is one. What a value means is CCSD's to judge.
//!
//! Canonical doc: "Project settings for `melt cred`" in `melt/docs/design/deploy.md`.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use ccsd_core::platform::Profile;
use serde_json::Value;

use crate::deploy::Fields;

/// Where the file is when no option names it, under the current directory.
pub const DEFAULT_FILE: &str = "deploy/cred.yaml";

/// The file's keys. The nested keys are flat here, as `seal.dir` is `seal_dir`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub socket: Option<String>,
    pub store: Option<String>,
    pub store_id: Option<String>,
    pub profile: Option<String>,
    pub users_core: Option<u32>,
    pub users_service: Option<u32>,
    pub users_allow: Vec<u32>,
    pub users_admin: Vec<u32>,
    /// Each broker's UID and its provider.
    pub users_pg_brokers: Vec<(u32, String)>,
    pub seal_socket: Option<String>,
    pub seal_uid: Option<u32>,
    pub seal_key: Option<String>,
    pub seal_dir: Option<String>,
    /// Where Melt keeps the records of the roles it starts. `melt cred` does not use it, nor `start`.
    pub state: Option<String>,
    /// The roles this host runs, in start order (`crate::init_host::cred_stage`).
    pub start: Vec<Start>,
}

/// One role `melt init-host` starts.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Start {
    pub role: String,
    /// The UID, and the GID if any, the role runs as (`crate::init_host::cred_user`).
    pub user: Option<(u32, Option<u32>)>,
    /// What follows the role on its command line, unchanged.
    pub args: Vec<String>,
    /// The text in the role's output that says it is ready.
    pub ready: Option<String>,
}

/// The settings in `path`, or `None` when no file is there.
pub fn read(path: &Path) -> Result<Option<Settings>, String> {
    let name = path.display();
    let file = match OpenOptions::new()
        .read(true)
        // A link is no regular file, and a FIFO must not hold the command up.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None)
        }
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(format!("{name}: not a regular file"))
        }
        Err(e) => return Err(format!("{name}: {e}")),
    };
    check_file(&file).map_err(|e| format!("{name}: {e}"))?;
    let mut text = String::new();
    (&file)
        .read_to_string(&mut text)
        .map_err(|e| format!("{name}: {e}"))?;
    parse(&name.to_string(), &text).map(Some)
}

fn check_file(file: &File) -> Result<(), String> {
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    // SAFETY: geteuid cannot fail.
    let me = unsafe { libc::geteuid() };
    if meta.uid() != me && meta.uid() != 0 {
        return Err(format!(
            "its owner is UID {}, and must be UID {me} or root",
            meta.uid()
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!(
            "its mode is {:04o}, and group and other must not be able to write it",
            meta.mode() & 0o7777
        ));
    }
    Ok(())
}

/// Parses `text`. `name` is the file, for the refusals.
pub(crate) fn parse(name: &str, text: &str) -> Result<Settings, String> {
    let doc: Value = serde_saphyr::from_str(text).map_err(|e| format!("{name}: {e}"))?;
    let mut top = Fields::new(name, &doc)?;
    let mut s = Settings {
        socket: absolute(&mut top, "socket")?,
        store: absolute(&mut top, "store")?,
        store_id: hex(&mut top, "store_id")?,
        profile: top.string("profile")?,
        state: absolute(&mut top, "state")?,
        ..Settings::default()
    };
    if let Some(p) = &s.profile {
        Profile::parse(p).map_err(|_| {
            format!("{name}: profile must be development or hardened, and is {p:?}")
        })?;
    }
    if let Some(v) = top.get("users") {
        let mut users = Fields::new(&format!("{name}: users"), v)?;
        s.users_core = uid(&mut users, "core")?;
        s.users_service = uid(&mut users, "service")?;
        s.users_allow = uids(&mut users, "allow")?;
        s.users_admin = uids(&mut users, "admin")?;
        for v in list(&mut users, "pg_brokers")? {
            let mut broker = Fields::new(&format!("{name}: users: pg_brokers"), v)?;
            let id = uid(&mut broker, "uid")?
                .ok_or_else(|| format!("{name}: users: pg_brokers: uid is required"))?;
            s.users_pg_brokers.push((id, broker.required("provider")?));
            broker.done()?;
        }
        users.done()?;
    }
    if let Some(v) = top.get("seal") {
        let mut seal = Fields::new(&format!("{name}: seal"), v)?;
        s.seal_socket = absolute(&mut seal, "socket")?;
        s.seal_uid = uid(&mut seal, "uid")?;
        s.seal_key = hex(&mut seal, "key")?;
        s.seal_dir = absolute(&mut seal, "dir")?;
        seal.done()?;
    }
    for v in list(&mut top, "start")? {
        let mut entry = Fields::new(&format!("{name}: start"), v)?;
        let role = entry.required("role")?;
        if !super::is_role(&role) {
            return Err(format!("{name}: start: {role:?} is no role of melt cred"));
        }
        // The records of a role are files named after it.
        if s.start.iter().any(|e| e.role == role) {
            return Err(format!("{name}: start: role {role} is listed twice"));
        }
        let args = list(&mut entry, "args")?
            .iter()
            .map(|v| {
                v.as_str().map(String::from).ok_or_else(|| {
                    format!("{name}: start: args of {role} must be text, and one is {v}: put it in quotes")
                })
            })
            .collect::<Result<_, _>>()?;
        let user = entry
            .get("user")
            .map(|v| {
                user_of(v).ok_or_else(|| {
                    format!("{name}: start: user of {role} must be a UID or UID:GID, and is {v}")
                })
            })
            .transpose()?;
        let ready = entry.string("ready")?;
        entry.done()?;
        s.start.push(Start {
            role,
            user,
            args,
            ready,
        });
    }
    top.done()?;
    Ok(s)
}

fn absolute(f: &mut Fields, key: &'static str) -> Result<Option<String>, String> {
    match f.string(key)? {
        Some(p) if !Path::new(&p).is_absolute() => Err(format!(
            "{}: {key} must be an absolute path, and is {p:?}",
            f.what
        )),
        p => Ok(p),
    }
}

/// Hex digits, which YAML reads as a number when all of them are decimal.
fn hex(f: &mut Fields, key: &'static str) -> Result<Option<String>, String> {
    let text = f
        .string(key)
        .map_err(|e| format!("{e}: put the hex digits in quotes"))?;
    match text {
        Some(v) if !v.bytes().all(|b| b.is_ascii_hexdigit()) => Err(format!(
            "{}: {key} must be hex digits, and is {v:?}",
            f.what
        )),
        text => Ok(text),
    }
}

fn as_uid(what: &str, key: &str, v: &Value) -> Result<u32, String> {
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| format!("{what}: {key} must be a UID, a whole number, and is {v}"))
}

/// A UID, or `UID:GID`, of digits alone: a number parses with a sign too.
fn user_of(v: &Value) -> Option<(u32, Option<u32>)> {
    let id = |text: &str| {
        let digits = text.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| text.parse().ok()).flatten()
    };
    let text = match v {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    Some(match text.split_once(':') {
        Some((uid, gid)) => (id(uid)?, Some(id(gid)?)),
        None => (id(&text)?, None),
    })
}

fn uid(f: &mut Fields, key: &'static str) -> Result<Option<u32>, String> {
    f.get(key).map(|v| as_uid(&f.what, key, v)).transpose()
}

fn uids(f: &mut Fields, key: &'static str) -> Result<Vec<u32>, String> {
    list(f, key)?
        .iter()
        .map(|v| as_uid(&f.what, key, v))
        .collect()
}

fn list<'a>(f: &mut Fields<'a>, key: &'static str) -> Result<&'a [Value], String> {
    match f.get(key) {
        None => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err(format!("{}: {key} must be a list", f.what)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_is_read() {
        let text = "\
socket: /r/core.sock
store: /s
store_id: \"00112233445566778899001122334455\"
profile: hardened
users:
  core: 1
  service: 2
  allow: [3, 4]
  admin: [3]
  pg_brokers:
    - {uid: 4, provider: melt-pg}
seal: {socket: /r/seal.sock, uid: 5, key: ab, dir: /k}
state: /st
start:
  - {role: seal-service, user: 2:6}
  - {role: core, user: 1, args: [--responder, \"3\"], ready: up}
";
        let want = Settings {
            socket: Some("/r/core.sock".into()),
            store: Some("/s".into()),
            store_id: Some("00112233445566778899001122334455".into()),
            profile: Some("hardened".into()),
            users_core: Some(1),
            users_service: Some(2),
            users_allow: vec![3, 4],
            users_admin: vec![3],
            users_pg_brokers: vec![(4, "melt-pg".into())],
            seal_socket: Some("/r/seal.sock".into()),
            seal_uid: Some(5),
            seal_key: Some("ab".into()),
            seal_dir: Some("/k".into()),
            state: Some("/st".into()),
            start: vec![
                Start {
                    role: "seal-service".into(),
                    user: Some((2, Some(6))),
                    ..Start::default()
                },
                Start {
                    role: "core".into(),
                    user: Some((1, None)),
                    args: vec!["--responder".into(), "3".into()],
                    ready: Some("up".into()),
                },
            ],
        };
        assert_eq!(parse("F", text), Ok(want));
        assert_eq!(parse("F", "{}"), Ok(Settings::default()));
    }

    #[test]
    fn each_refusal_names_the_file_and_the_key() {
        for (text, names) in [
            ("sockets: /a", "F: unknown field sockets"),
            ("users: {admins: [1]}", "F: users: unknown field admins"),
            ("seal: {password: x}", "F: seal: unknown field password"),
            ("socket: core.sock", "F: socket must be an absolute path"),
            ("seal: {dir: k}", "F: seal: dir must be an absolute path"),
            ("profile: strict", "F: profile must be"),
            ("users: {core: root}", "F: users: core must be a UID"),
            (
                "users: {service: 4294967296}",
                "F: users: service must be a UID",
            ),
            ("users: {allow: [1, -1]}", "F: users: allow must be a UID"),
            ("users: {admin: 1}", "F: users: admin must be a list"),
            (
                "users: {pg_brokers: [{provider: p}]}",
                "F: users: pg_brokers: uid is required",
            ),
            (
                "users: {pg_brokers: [{uid: 1}]}",
                "F: users: pg_brokers: provider is required",
            ),
            (
                "store_id: 11223344556677889900112233445566",
                "F: store_id must be text: put the hex digits in quotes",
            ),
            (
                "store_id: FILL-IN-ID",
                "F: store_id must be hex digits, and is",
            ),
            (
                "seal: {key: FILL-IN-SEAL-KEY}",
                "F: seal: key must be hex digits, and is",
            ),
            ("state: st", "F: state must be an absolute path"),
            ("start: core", "F: start must be a list"),
            ("start: [{args: [a]}]", "F: start: role is required"),
            ("start: [{role: ccsd}]", "F: start: \"ccsd\" is no role"),
            (
                "start: [{role: core}, {role: core}]",
                "F: start: role core is listed twice",
            ),
            (
                "start: [{role: core, args: [--admin, 7]}]",
                "F: start: args of core must be text",
            ),
            (
                "start: [{role: core, uid: 7}]",
                "F: start: unknown field uid",
            ),
            (
                "start: [{role: core, user: ccsd}]",
                "F: start: user of core must be a UID or UID:GID",
            ),
            (
                "start: [{role: core, user: FILL-IN-CORE-UID}]",
                "F: start: user of core must be a UID or UID:GID, and is \"FILL-IN-CORE-UID\"",
            ),
            (
                "start: [{role: core, user: \"7:\"}]",
                "F: start: user of core must be a UID or UID:GID",
            ),
            (
                "start: [{role: core, user: \"+7\"}]",
                "F: start: user of core must be a UID or UID:GID",
            ),
            (
                "start: [{role: core, user: 4294967296}]",
                "F: start: user of core must be a UID or UID:GID",
            ),
            ("socket: [", "F: "),
            ("- socket", "F must be a mapping"),
        ] {
            let e = parse("F", text).expect_err(text);
            assert!(e.starts_with(names), "{text}: {e}");
        }
    }
}
