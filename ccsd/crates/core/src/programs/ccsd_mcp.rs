//! `ccsd-mcp`: the optional MCP interface (ADR 0016) as its own process.
//!
//! ```text
//! ccsd-mcp --enable-mcp --core-socket PATH --mcp-uid UID [--core-timeout-ms MS]
//! ```
//!
//! It speaks MCP (JSON-RPC 2.0, one message per line) on stdin and stdout and
//! talks to core over core's socket. It is off by default: without
//! `--enable-mcp` it exits 2 and reads nothing. It refuses to start as root or
//! as any UID but `--mcp-uid`, the UID core lists with `ccsd --mcp-peer`. Core
//! decides and audits every call from the socket's kernel peer UID, and answers
//! that UID three messages only.
//!
//! Exit status: 0 when stdin ends, 2 for a refused start.

use std::io::{stdin, stdout, BufReader};
use std::process::ExitCode;
use std::time::Duration;

use crate::mcp::{McpConfig, McpServer};

const USAGE: &str =
    "usage: ccsd-mcp --enable-mcp --core-socket PATH --mcp-uid UID [--core-timeout-ms MS]";

fn parse(mut args: impl Iterator<Item = String>) -> Result<(McpConfig, u32), String> {
    let (mut enabled, mut socket, mut uid) = (false, None, None);
    let mut timeout = Duration::from_secs(10);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--enable-mcp" => enabled = true,
            "--core-socket" => socket = Some(value()?),
            "--mcp-uid" => {
                let v = value()?;
                uid = Some(v.parse::<u32>().map_err(|_| format!("invalid UID {v:?}"))?);
            }
            "--core-timeout-ms" => {
                let v = value()?;
                match v.parse::<u64>() {
                    Ok(ms) if ms > 0 => timeout = Duration::from_millis(ms),
                    _ => return Err("--core-timeout-ms must be a positive number".into()),
                }
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if !enabled {
        return Err("the MCP interface is off: pass --enable-mcp to turn it on".into());
    }
    let socket = socket.ok_or("--core-socket is required")?;
    let uid = uid.ok_or("--mcp-uid is required")?;
    let mut cfg = McpConfig::new(socket);
    cfg.core_timeout = timeout;
    Ok((cfg, uid))
}

/// The `ccsd-mcp` program. See [the contract](crate::programs).
pub fn ccsd_mcp(args: Vec<std::ffi::OsString>) -> ExitCode {
    let (cfg, want) = match parse(super::utf8_args(args)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("ccsd-mcp: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 || euid != want {
        eprintln!("ccsd-mcp: refusing to start as UID {euid}: it must run as --mcp-uid {want}, never root");
        return ExitCode::from(2);
    }
    let server = McpServer::new(cfg);
    match server.serve(BufReader::new(stdin().lock()), stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ccsd-mcp: {e}");
            ExitCode::from(2)
        }
    }
}
