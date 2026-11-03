//! The `VolumeProvider` for fastenv's version 1 wire (`ctl-native-agent-volume-wire`, `docs/architecture.md`, "The
//! native agent sandbox"). [`crate::native_agent_volumes`] builds the two volumes of a native agent turn against a
//! provider trait. This file implements that trait for [`WireHost`], over the same unix socket, frames and
//! envelope the job and agent adapters use. ctl links neither fastenv nor melt-runtime
//! (`scripts/product-deps.toml`). The server side is `crates/fastenv/src/agent_volume_wire.rs` in the monorepo,
//! specified in `crates/fastenv/docs/service-seam.md`, "The native agent volume frames, as implemented".
//!
//! The frames and the rule each keeps:
//!
//! - `create_volume` is the query `agent_volume_create` with `{name, quota_bytes}`. The answer must name the volume
//!   and the quota that were asked about.
//! - `import_tree` is one `agent_volume_put` per manifest entry, in manifest order (a directory before what is in
//!   it). A file is read from the approved worktree and sent in chunks of at most [`CHUNK_BYTES`], each at the
//!   offset the file has reached. A file that is not a regular file when it is read, that is another file than
//!   the one the manifest listed, or whose length is not the listed length is refused as `worktree-changed`.
//!   Nothing is sent from outside the worktree. A path that is not UTF-8 is refused.
//! - `remove_volume` is `agent_volume_remove`. An absent volume has nothing to remove, as the trait says.
//! - `list_volumes` is `agent_volume_list`. The answer must name the prefix that was asked about, say it is
//!   complete and list names that start with it. A list that was not observed is an error, never an empty one,
//!   because the restart reaper reads an empty list as "nothing left".
//!
//! A refusal by the server keeps its name when it is one this file knows ([`SERVER_REFUSALS`]). Any other failure
//! is named by what is known of it: `volume-provider-unavailable` (nothing was sent), `volume-provider-unknown`
//! (the request was sent and no reply came), `volume-provider-failed` and `volume-provider-malformed`.
//!
//! A server that does not list a frame in its operations makes the volumes unsupported, naming the frame.
//! [`volume_host_support`] is that check.
//!
//! The adapter is exercised in `native_agent_volume_wire_tests.rs` against a server double that speaks the
//! documented frames, once over a real unix socket. It has not been run against the real fastenv server in one
//! process, because that needs ctl to link fastenv. The fastenv side is driven by hand-written frames in
//! `crates/fastenv/tests/wire_agent_volumes.rs` against the real server.

use crate::native_agent_volumes::{
    EntryKind, TreeManifest, VolumeProvider, VolumeRefusal, VOLUME_PREFIX,
};
use crate::native_ci::HostError;
use crate::native_wire::{WireCapabilities, WireHost, WireIo, WIRE_VERSION};
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The queries a server must list to hold the volumes of a native agent turn.
pub const REQUIRED_VOLUME_OPERATIONS: [&str; 4] = [
    "agent_volume_create",
    "agent_volume_put",
    "agent_volume_remove",
    "agent_volume_list",
];
/// The most file bytes one `agent_volume_put` carries. The server refuses a larger chunk.
pub const CHUNK_BYTES: usize = 256 * 1024;

/// The refusal names the server uses that this file passes through unchanged.
pub const SERVER_REFUSALS: [&str; 16] = [
    "volume-name",
    "volume-quota",
    "volume-exists",
    "volume-limit",
    "volume-absent",
    "volume-prefix",
    "volume-quota-exceeded",
    "volume-entries-exceeded",
    "path-escape",
    "path-secret",
    "path-through-symlink",
    "path-exists",
    "parent-absent",
    "symlink-escapes-volume",
    "offset-mismatch",
    "chunk-too-large",
];

/// `Ok` when the server lists every frame the volumes need. `Err` names the first one it does not.
pub fn volume_host_support(caps: &WireCapabilities) -> Result<(), String> {
    for op in REQUIRED_VOLUME_OPERATIONS {
        if !caps.lists(op) {
            return Err(format!("server operation `{op}`"));
        }
    }
    Ok(())
}

fn refusal(name: &'static str, detail: impl Into<String>) -> VolumeRefusal {
    VolumeRefusal {
        name,
        detail: detail.into(),
    }
}

fn malformed(frame: &str, what: &str) -> VolumeRefusal {
    refusal(
        "volume-provider-malformed",
        format!("{frame}: the answer {what}"),
    )
}

fn known(field: &str) -> Option<&'static str> {
    SERVER_REFUSALS.iter().copied().find(|n| *n == field)
}

fn of_host_error(frame: &str, e: HostError) -> VolumeRefusal {
    match e {
        HostError::Unsupported { field, reason } => match known(&field) {
            Some(name) => refusal(name, format!("{frame}: {reason}")),
            None => refusal(
                "volume-provider-refused",
                format!("{frame}: refused `{field}`: {reason}"),
            ),
        },
        HostError::Unknown(m) => refusal(
            "volume-provider-unknown",
            format!("{frame}: {m}; the effect is not known"),
        ),
        HostError::Unavailable(m) => {
            refusal("volume-provider-unavailable", format!("{frame}: {m}"))
        }
        HostError::Failed(m) => refusal("volume-provider-failed", format!("{frame}: {m}")),
    }
}

impl<T: WireIo> WireHost<T> {
    /// One volume query. Anything that is not a result is an error carrying the server's refusal by name.
    fn volume_query(&self, query: &str, mut frame: Value) -> Result<Value, VolumeRefusal> {
        if !self.wire_capabilities().lists(query) {
            return Err(refusal(
                "volume-provider-unsupported",
                format!("the server does not serve {query}"),
            ));
        }
        frame["protocol"] = json!(WIRE_VERSION);
        frame["query"] = json!(query);
        let reply = self.call(frame).map_err(|e| of_host_error(query, e))?;
        let bound = self.wire_capabilities().max_frame_bytes;
        let size = reply.to_string().len();
        if size > bound {
            return Err(refusal(
                "volume-provider-malformed",
                format!("the {query} answer is {size} bytes, over the {bound} frame bound"),
            ));
        }
        if reply.get("ok") == Some(&Value::Bool(true)) {
            return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
        }
        Err(of_host_error(query, crate::native_wire::error_of(&reply)))
    }

    fn put(&self, name: &str, path: &str, kind: &str, extra: Value) -> Result<(), VolumeRefusal> {
        let mut frame = json!({"name": name, "path": path, "kind": kind});
        if let Some(o) = extra.as_object() {
            for (k, v) in o {
                frame[k] = v.clone();
            }
        }
        let r = self.volume_query("agent_volume_put", frame)?;
        if r.get("name").and_then(Value::as_str) != Some(name)
            || r.get("path").and_then(Value::as_str) != Some(path)
        {
            return Err(malformed(
                "agent_volume_put",
                "does not name the volume and entry that were asked about",
            ));
        }
        Ok(())
    }

    fn put_file(
        &self,
        name: &str,
        path: &str,
        root: &Path,
        rel: &Path,
        size: u64,
    ) -> Result<(), VolumeRefusal> {
        let changed =
            |what: String| refusal("worktree-changed", format!("{}: {what}", rel.display()));
        let full = root.join(rel);
        let before = fs::symlink_metadata(&full)
            .map_err(|e| refusal("worktree-unreadable", format!("{}: {e}", full.display())))?;
        if !before.is_file() {
            return Err(changed("is no longer a regular file".into()));
        }
        let mut f = fs::File::open(&full)
            .map_err(|e| refusal("worktree-unreadable", format!("{}: {e}", full.display())))?;
        let opened = f
            .metadata()
            .map_err(|e| refusal("worktree-unreadable", format!("{}: {e}", full.display())))?;
        if (opened.dev(), opened.ino()) != (before.dev(), before.ino()) {
            return Err(changed("was replaced while it was read".into()));
        }
        let mut offset = 0u64;
        let mut buf = vec![0u8; CHUNK_BYTES];
        loop {
            let mut n = 0;
            // Fill the chunk: a short read is not the end of the file.
            while n < buf.len() {
                let k = f.read(&mut buf[n..]).map_err(|e| {
                    refusal("worktree-unreadable", format!("{}: {e}", full.display()))
                })?;
                if k == 0 {
                    break;
                }
                n += k;
            }
            if n == 0 && offset > 0 {
                break;
            }
            if offset + n as u64 > size {
                return Err(changed(format!("grew past its listed {size} bytes")));
            }
            self.put(
                name,
                path,
                "file",
                json!({"offset": offset, "data_hex": crate::native_ci::hex(&buf[..n])}),
            )?;
            offset += n as u64;
            if n < buf.len() {
                break;
            }
        }
        if offset != size {
            return Err(changed(format!("is {offset} bytes, listed as {size}")));
        }
        Ok(())
    }
}

fn utf8<'a>(p: &'a Path, what: &str) -> Result<&'a str, VolumeRefusal> {
    p.to_str().ok_or_else(|| {
        refusal(
            "worktree-unreadable",
            format!("{what} {} is not UTF-8", p.display()),
        )
    })
}

impl<T: WireIo> VolumeProvider for WireHost<T> {
    fn create_volume(&self, name: &str, quota_bytes: u64) -> Result<(), VolumeRefusal> {
        let r = self.volume_query(
            "agent_volume_create",
            json!({"name": name, "quota_bytes": quota_bytes}),
        )?;
        if r.get("name").and_then(Value::as_str) != Some(name)
            || r.get("quota_bytes").and_then(Value::as_u64) != Some(quota_bytes)
        {
            return Err(malformed(
                "agent_volume_create",
                "does not name the volume and quota that were asked about",
            ));
        }
        Ok(())
    }

    fn import_tree(&self, name: &str, tree: &TreeManifest) -> Result<(), VolumeRefusal> {
        for e in &tree.entries {
            let rel = utf8(&e.rel, "the entry")?;
            match &e.kind {
                EntryKind::Dir => self.put(name, rel, "dir", json!({}))?,
                EntryKind::Symlink { target } => {
                    let t = utf8(target, "the symlink target")?;
                    self.put(name, rel, "symlink", json!({"target": t}))?
                }
                EntryKind::File { size } => self.put_file(name, rel, &tree.root, &e.rel, *size)?,
            }
        }
        Ok(())
    }

    fn remove_volume(&self, name: &str) -> Result<(), VolumeRefusal> {
        let r = self.volume_query("agent_volume_remove", json!({"name": name}))?;
        if r.get("name").and_then(Value::as_str) != Some(name) {
            return Err(malformed(
                "agent_volume_remove",
                "does not name the volume that was asked about",
            ));
        }
        if r.get("removed").and_then(Value::as_bool).is_none() {
            return Err(malformed(
                "agent_volume_remove",
                "does not say whether it removed",
            ));
        }
        Ok(())
    }

    fn list_volumes(&self, prefix: &str) -> Result<Vec<String>, VolumeRefusal> {
        let r = self.volume_query("agent_volume_list", json!({"prefix": prefix}))?;
        if r.get("prefix").and_then(Value::as_str) != Some(prefix) {
            return Err(malformed(
                "agent_volume_list",
                "does not name the prefix that was asked about",
            ));
        }
        if r.get("complete") != Some(&Value::Bool(true)) {
            return Err(malformed(
                "agent_volume_list",
                "does not say it is complete",
            ));
        }
        let names: Option<Vec<String>> = r.get("volumes").and_then(Value::as_array).and_then(|a| {
            a.iter()
                .map(|n| n.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        });
        let names = names.ok_or_else(|| malformed("agent_volume_list", "lists no volumes"))?;
        if names
            .iter()
            .any(|n| !n.starts_with(prefix) || !n.starts_with(VOLUME_PREFIX))
        {
            return Err(malformed(
                "agent_volume_list",
                "lists a volume that does not carry the prefix",
            ));
        }
        Ok(names)
    }
}

#[cfg(test)]
#[path = "native_agent_volume_wire_tests.rs"]
mod native_agent_volume_wire_tests;
