// fastenv-line-client — a second principal's own process for the Native conformance cases
// (feature `fastenv-native-service-case-bodies-identity`).
//
// Canonical docs: "Conformance suite, as implemented" in crates/fastenv/docs/service-seam.md.
//
// The version 1 gate pins every request line to the process that sent it (SCM_CREDENTIALS), so a
// second enrolled principal must send from a process of its own. The Native harness starts this
// program through `ThrowawayServer::spawn_enrolled`, which enrolls this pid and writes its token.
//
//   fastenv-line-client SOCKET REQUESTS
//
// REQUESTS is a FIFO the harness writes. Each line read from it is sent exactly as read on a fresh
// connection to SOCKET, which is closed after its first reply line (a stream open returns its opening
// reply), and that reply line is written to stdout. The harness puts the token in the line, so this
// program decides nothing: it is only the sending process. It exits when the FIFO closes.
//
// A job outlives the connection that prepared it (`fastenv-job-outlives-preparing-connection`), so
// no line needs a connection kept open.

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: fastenv-line-client SOCKET REQUESTS");
        std::process::exit(2);
    }
    if let Err(e) = fastenv::conformance::native::line_client(&args[1], &args[2]) {
        eprintln!("fastenv-line-client: {}: {e}", args[2]);
        std::process::exit(2);
    }
}
