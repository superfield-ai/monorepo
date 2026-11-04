// fastenv-throwaway — run one command against a throwaway rootless version 1 server
// (feature `fastenv-throwaway-rootless-server-for-tests`).
//
// Canonical docs: "A throwaway server for tests" in crates/fastenv/docs/service-seam.md.
//
// For a CI shell that cannot link the library helper (`fastenv::throwaway`). It starts the server,
// starts COMMAND enrolled as the host controller with the grant in --grant, writes its token to
// --token-file, passes the socket as FASTENV_THROWAWAY_SOCKET, prints COMMAND's output, tears the
// server down, and exits with COMMAND's exit code. Each refusal is printed by name and exits 3.
//
//   fastenv-throwaway (--ns PATH | --workspace DIR --target-dir DIR) --parent DIR --grant FILE \
//     --token-file PATH [--integrations FILE] -- COMMAND [ARGS...]

use std::io::Read;
use std::path::PathBuf;
use std::process::Command;

use clap::Parser;
use fastenv::socket_grant::Grant;
use fastenv::throwaway::{Integrations, Launcher, Options, ThrowawayServer};

#[derive(Parser)]
#[command(name = "fastenv-throwaway")]
struct Args {
    /// A fastenv-ns binary to use as is. It is never replaced by the installed launcher.
    #[arg(long, conflicts_with = "workspace")]
    ns: Option<PathBuf>,
    /// Build fastenv-ns from this workspace root.
    #[arg(long, requires = "target_dir")]
    workspace: Option<PathBuf>,
    /// Where the workspace build goes.
    #[arg(long)]
    target_dir: Option<PathBuf>,
    /// The directory the private root is made under.
    #[arg(long)]
    parent: PathBuf,
    /// A JSON `socket_grant::Grant` the command's token carries.
    #[arg(long)]
    grant: PathBuf,
    /// Where the command's token is written, mode 0600.
    #[arg(long)]
    token_file: PathBuf,
    /// A JSON `throwaway::Integrations` file: images, volumes, worker_max.
    #[arg(long)]
    integrations: Option<PathBuf>,
    /// The principal the command is enrolled as.
    #[arg(long, default_value = "throwaway-controller")]
    principal: String,
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

fn main() {
    let a = Args::parse();
    let launcher = match (a.ns, a.workspace, a.target_dir) {
        (Some(p), _, _) => Launcher::Named(p),
        (None, Some(workspace), Some(target_dir)) => Launcher::Workspace {
            workspace,
            target_dir,
        },
        _ => {
            eprintln!("fastenv-throwaway: name --ns, or --workspace with --target-dir");
            std::process::exit(2);
        }
    };
    let refused = |e: &dyn std::fmt::Display| -> ! {
        eprintln!("fastenv-throwaway: {e}");
        std::process::exit(3);
    };
    let integrations = match &a.integrations {
        Some(p) => Integrations::read(p).unwrap_or_else(|e| refused(&e)),
        None => Integrations::default(),
    };
    let grant: Grant = std::fs::read_to_string(&a.grant)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
        .unwrap_or_else(|e| refused(&format!("grant {}: {e}", a.grant.display())));
    let server = ThrowawayServer::start(&Options {
        launcher,
        parent: a.parent,
        integrations,
    })
    .unwrap_or_else(|e| refused(&e));
    eprintln!(
        "fastenv-throwaway: version 1 server on {}",
        server.socket().display()
    );
    let mut cmd = Command::new(&a.command[0]);
    cmd.args(&a.command[1..])
        .env("FASTENV_THROWAWAY_SOCKET", server.socket());
    let mut child = server
        .spawn_enrolled(&cmd, &a.principal, &grant, &a.token_file)
        .unwrap_or_else(|e| refused(&e));
    let mut err = child.stderr.take().expect("piped");
    let errs = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = err.read_to_end(&mut s);
        s
    });
    let mut out = Vec::new();
    let _ = child.stdout.take().expect("piped").read_to_end(&mut out);
    let status = child.wait().expect("wait for the command");
    print!("{}", String::from_utf8_lossy(&out));
    eprint!(
        "{}",
        String::from_utf8_lossy(&errs.join().unwrap_or_default())
    );
    drop(server);
    std::process::exit(status.code().unwrap_or(1));
}
