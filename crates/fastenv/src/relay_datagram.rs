// relay_datagram.rs — the relay's one datagram class: how a job in the grant
// namespace reaches one declared UDP peer, such as the API server's QUIC queue
// API, without a general UDP socket, a route or a resolver.
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("The datagram class, as
//     implemented", and `DATAGRAM_FOLLOW_ONS` under "Protocol compatibility,
//     as implemented")
//   - melt/docs/decisions.md 2026-10-01 (melt keeps QUIC as its internal
//     transport)
//
// Owner decision of 5 November 2026: fastenv builds a relay-crossing datagram
// path, so a scaled native worker in its own job reaches the API server's
// QUIC queue API. This child of `relay.rs` is that path. It reuses the relay's
// setup-time socketpairs, its immutable endpoint ids, its open frame and its
// per-open authority check, and adds only what a datagram needs:
//
//   - **One flow per endpoint and peer.** A `datagram` endpoint declares one
//     literal peer address and has exactly one slot. The daemon opens one UDP
//     socket and connects it to that peer, so the kernel drops a datagram from
//     any other source and a send can reach no other address. The open frame
//     names no destination, so a caller-chosen peer is refused by name.
//   - **Packets keep their edges.** On the pair each packet is one frame:
//     a kind byte, a two-byte length and the payload. A packet larger than the
//     declared `max_packet_bytes` is dropped whole and counted, never split.
//   - **Bounded.** Each flow ends after `max_packets` packets both ways
//     together, and after `idle_timeout_ms` with nothing carried. The pair and
//     its buffers are charged to the ledger at setup like any pair.
//   - **Revocation and expiry end the flow.** The flow loop checks the grant
//     every tick. On revocation or expiry it closes its peer socket, writes an
//     end frame that names the reason, and answers every later packet with an
//     end frame naming the grant's refusal, so the next packet is refused by
//     name and never sent.
//   - **No descriptor past the agent.** The agent holds the job's end of the
//     pair and binds the declared loopback UDP port inside the job. It sends
//     no descriptor anywhere and the workload holds none.

use std::net::UdpSocket;

use super::*;

/// One frame on a datagram pair after the open: a packet, or the end of the
/// flow with the reason it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowFrame {
    Packet(Vec<u8>),
    End(Refusal),
}

const KIND_PACKET: u8 = 0;
const KIND_END: u8 = 1;

/// How often a live flow re-reads the grant. Revocation and expiry reach a
/// flow within one tick.
const TICK: Duration = Duration::from_millis(20);

/// The longest packet frame on a pair, set by its two-byte length.
const MAX_FLOW_FRAME: usize = u16::MAX as usize;

fn write_flow_frame(fd: RawFd, kind: u8, body: &[u8]) -> io::Result<()> {
    if body.len() > MAX_FLOW_FRAME {
        return Err(io::Error::other("flow frame too large"));
    }
    let mut out = Vec::with_capacity(3 + body.len());
    out.push(kind);
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
    write_all(fd, &out)
}

fn write_end(fd: RawFd, r: &Refusal) -> io::Result<()> {
    let body = serde_json::to_vec(r).map_err(io::Error::other)?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(io::Error::other("end frame too large"));
    }
    write_flow_frame(fd, KIND_END, &body)
}

/// What one read off a pair found.
enum Got {
    Frame(FlowFrame),
    /// A packet longer than the cap, read and discarded whole.
    Oversize(usize),
}

/// Read one flow frame within `timeout`. `Ok(None)` is EOF before any byte. A
/// packet longer than `cap` is read and dropped, so the stream stays in step.
fn read_flow_frame(fd: RawFd, cap: usize, timeout: Duration) -> io::Result<Option<Got>> {
    let deadline = Instant::now() + timeout;
    let mut head = [0u8; 3];
    if !read_exact_by(fd, &mut head, deadline)? {
        return Ok(None);
    }
    let n = u16::from_be_bytes([head[1], head[2]]) as usize;
    let mut body = vec![0u8; n];
    if n > 0 && !read_exact_by(fd, &mut body, deadline)? {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    match head[0] {
        KIND_PACKET if n > cap => Ok(Some(Got::Oversize(n))),
        KIND_PACKET => Ok(Some(Got::Frame(FlowFrame::Packet(body)))),
        KIND_END => serde_json::from_slice(&body)
            .map(|r| Some(Got::Frame(FlowFrame::End(r))))
            .map_err(io::Error::other),
        other => Err(io::Error::other(format!(
            "flow frame kind {other} is unknown"
        ))),
    }
}

/// Wait until `a` or `b` is readable, or `left` passes. Returns which.
fn poll_two(a: RawFd, b: RawFd, left: Duration) -> io::Result<(bool, bool)> {
    let mut fds = [
        libc::pollfd {
            fd: a,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: b,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: two valid pollfds.
    let n = unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            2,
            left.as_millis().min(i32::MAX as u128) as i32,
        )
    };
    if n < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok((false, false));
        }
        return Err(e);
    }
    let ready = |p: &libc::pollfd| p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0;
    Ok((ready(&fds[0]), ready(&fds[1])))
}

/// The local address a flow's peer socket binds: loopback for a loopback
/// peer, so a host-local flow never binds a routable address.
fn local_for(peer: &SocketAddr) -> SocketAddr {
    match (peer.ip().is_loopback(), peer.is_ipv4()) {
        (true, true) => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        (true, false) => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
        (false, true) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        (false, false) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    }
}

impl Relay {
    /// Whether the grant still holds for a live flow, and the flow-end reason
    /// when it does not.
    fn flow_stop(&self) -> Option<&'static str> {
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::NoExpiryCheck {
            return None;
        }
        if self.inner.closed.load(Ordering::SeqCst) || self.inner.revoked.load(Ordering::SeqCst) {
            return Some(FLOW_REVOKED);
        }
        if self.inner.clock.now_ms() >= self.inner.expires_unix_ms {
            return Some(FLOW_EXPIRED);
        }
        None
    }

    fn flow_budgeted(&self) -> bool {
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::NoFlowBudget {
            return false;
        }
        true
    }

    fn note_dropped(&self, reason: &str) {
        let mut g = self.inner.stats.lock().unwrap_or_else(|p| p.into_inner());
        *g.packets_dropped.entry(reason.to_owned()).or_default() += 1;
    }

    fn note_packet(&self, to_destination: bool, len: usize) {
        let mut g = self.inner.stats.lock().unwrap_or_else(|p| p.into_inner());
        if to_destination {
            g.packets_to_destination += 1;
            g.carried_to_destination += len as u64;
        } else {
            g.packets_to_job += 1;
            g.carried_to_job += len as u64;
        }
    }

    /// Serve the one slot of a datagram endpoint: admit the open exactly as
    /// any egress open is admitted, connect one UDP socket to the declared
    /// peer, then carry packets inside the flow's bounds until the flow ends.
    pub(super) fn serve_datagram_slot(&self, e: usize, s: usize, raw: RawFd, open: &Open) {
        let peer = match self.authorize_egress(e, open) {
            Ok(to) => to,
            Err(r) => {
                self.note_refusal(&r);
                let _ = write_frame(raw, &Reply::refused(r));
                return;
            }
        };
        let d = self.inner.endpoints[e].declared.clone();
        let Target::Datagram {
            max_packet_bytes,
            max_packets,
            idle_timeout_ms,
            ..
        } = d.to
        else {
            let r = refuse(
                CLASS_FLOW_MISMATCH,
                &format!("endpoint {:?} is not a datagram endpoint", d.name),
            );
            self.note_refusal(&r);
            let _ = write_frame(raw, &Reply::refused(r));
            return;
        };
        let sock = match UdpSocket::bind(local_for(&peer)).and_then(|u| u.connect(peer).map(|()| u))
        {
            Ok(u) => u,
            Err(err) => {
                let r = refuse(
                    DESTINATION_UNREACHABLE,
                    &format!("a UDP socket connected to the declared peer {peer}: {err}"),
                );
                self.note_refusal(&r);
                let _ = write_frame(raw, &Reply::refused(r));
                return;
            }
        };
        if write_frame(raw, &Reply::ok()).is_err() {
            return;
        }
        self.note_open(&format!("udp:{peer}"));
        self.mark_live(e, s, true);
        let budgeted = self.flow_budgeted();
        let cap = if budgeted {
            max_packet_bytes as usize
        } else {
            MAX_FLOW_FRAME
        };
        let idle = Duration::from_millis(idle_timeout_ms);
        let mut buf = vec![0u8; cap + 1];
        let mut count = 0u64;
        let mut last = Instant::now();
        let ended: &'static str = loop {
            if let Some(why) = self.flow_stop() {
                break why;
            }
            if budgeted && last.elapsed() >= idle {
                break FLOW_IDLE;
            }
            let (from_job, from_peer) = match poll_two(raw, sock.as_raw_fd(), TICK) {
                Ok(v) => v,
                Err(_) => break FLOW_JOB_CLOSED,
            };
            if from_job {
                match read_flow_frame(raw, cap, FRAME_TIMEOUT) {
                    Ok(Some(Got::Frame(FlowFrame::Packet(p)))) => {
                        if budgeted && count >= max_packets {
                            break FLOW_PACKETS_EXHAUSTED;
                        }
                        // The grant is read again right before a byte leaves
                        // the host, so a packet sent after a revocation is
                        // never carried.
                        if let Some(why) = self.flow_stop() {
                            break why;
                        }
                        if sock.send(&p).is_ok() {
                            count += 1;
                            last = Instant::now();
                            self.note_packet(true, p.len());
                        }
                    }
                    Ok(Some(Got::Oversize(_))) => self.note_dropped(FLOW_PACKET_TOO_LARGE),
                    Ok(Some(Got::Frame(FlowFrame::End(_)))) => break FLOW_FRAME_MALFORMED,
                    Ok(None) => break FLOW_JOB_CLOSED,
                    Err(_) => break FLOW_FRAME_MALFORMED,
                }
            }
            if from_peer {
                match sock.recv(&mut buf) {
                    Ok(n) if n > cap => self.note_dropped(FLOW_PACKET_TOO_LARGE),
                    Ok(n) => {
                        if budgeted && count >= max_packets {
                            break FLOW_PACKETS_EXHAUSTED;
                        }
                        if write_flow_frame(raw, KIND_PACKET, &buf[..n]).is_err() {
                            break FLOW_JOB_CLOSED;
                        }
                        count += 1;
                        last = Instant::now();
                        self.note_packet(false, n);
                    }
                    // A peer that is not listening answers with ICMP, which a
                    // connected socket reports here. The flow goes on: QUIC
                    // retries, and the bounds still end it.
                    Err(_) => {}
                }
            }
        };
        // The peer socket closes first, so nothing more reaches the peer.
        drop(sock);
        self.mark_live(e, s, false);
        {
            let mut g = self.inner.stats.lock().unwrap_or_else(|p| p.into_inner());
            g.live = g.live.saturating_sub(1);
            *g.flow_ends.entry(ended.to_owned()).or_default() += 1;
        }
        if ended == FLOW_JOB_CLOSED {
            return;
        }
        let end = refuse(
            ended,
            &format!(
                "the flow of endpoint {:?} to {peer} ended after {count} packets",
                d.name
            ),
        );
        if write_end(raw, &end).is_err() {
            return;
        }
        // Every later packet is answered by name and never sent: the grant's
        // own refusal when it no longer holds, or the reason the flow ended.
        let wait = idle.min(FRAME_TIMEOUT);
        loop {
            match read_flow_frame(raw, MAX_FLOW_FRAME, wait) {
                Ok(Some(Got::Frame(FlowFrame::Packet(_)))) | Ok(Some(Got::Oversize(_))) => {
                    let r = match self.admit() {
                        Err(r) => r,
                        Ok(()) => end.clone(),
                    };
                    self.note_refusal(&r);
                    if write_end(raw, &r).is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    }
}

/// The agent's half of a datagram endpoint, inside the job: bind the declared
/// loopback UDP port, take the first local sender as the flow's one job-side
/// peer, open the slot by naming the id the daemon bound to it, and carry
/// packets both ways. A packet from any other local sender, or one larger than
/// the declared bound, is dropped.
pub(super) fn agent_flow(e: &AgentEndpoint) {
    let Some(port) = e.listen_port else {
        return;
    };
    let cap = e.max_packet_bytes.unwrap_or(MIN_DATAGRAM_BYTES) as usize;
    let fd = e.first_fd;
    let Ok(sock) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)) else {
        eprintln!("fastenv-relay: cannot bind udp 127.0.0.1:{port}");
        return;
    };
    let mut buf = vec![0u8; cap + 1];
    let (first, local) = loop {
        match sock.recv_from(&mut buf) {
            Ok((n, from)) if n <= cap && from.ip().is_loopback() => {
                break (buf[..n].to_vec(), from)
            }
            Ok(_) => continue,
            Err(_) => return,
        }
    };
    if write_frame(fd, &Open::of(&e.endpoint, 0)).is_err() {
        return;
    }
    match read_frame::<Reply>(fd, FRAME_TIMEOUT) {
        Ok(Some(r)) if r.ok => {}
        Ok(Some(r)) => {
            if let Some(x) = r.refusal {
                eprintln!("fastenv-relay: refused: {x}");
            }
            return;
        }
        _ => return,
    }
    if write_flow_frame(fd, KIND_PACKET, &first).is_err() {
        return;
    }
    loop {
        let (from_daemon, from_job) = match poll_two(fd, sock.as_raw_fd(), Duration::from_secs(1)) {
            Ok(v) => v,
            Err(_) => break,
        };
        if from_daemon {
            match read_flow_frame(fd, MAX_FLOW_FRAME, FRAME_TIMEOUT) {
                Ok(Some(Got::Frame(FlowFrame::Packet(p)))) => {
                    let _ = sock.send_to(&p, local);
                }
                Ok(Some(Got::Frame(FlowFrame::End(r)))) => {
                    eprintln!("fastenv-relay: flow ended: {r}");
                }
                Ok(Some(Got::Oversize(_))) => {}
                _ => break,
            }
        }
        if from_job {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) if n <= cap && from == local => {
                    if write_flow_frame(fd, KIND_PACKET, &buf[..n]).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
    }
    // SAFETY: the slot is spent; nothing else in the agent holds it.
    unsafe { libc::close(fd) };
}

/// The whole capability one datagram pair carries, for the side that holds
/// the job's end: after `job::open`, send packets and read packets or the end
/// of the flow. Public so that a test can hold a pair the way the agent does.
pub mod job_datagram {
    use super::*;

    /// Send one packet on an opened datagram pair.
    pub fn send(fd: RawFd, packet: &[u8]) -> io::Result<()> {
        write_flow_frame(fd, KIND_PACKET, packet)
    }

    /// Read the next packet or end frame within `timeout`. `Ok(None)` is EOF.
    pub fn recv(fd: RawFd, timeout: Duration) -> io::Result<Option<FlowFrame>> {
        match read_flow_frame(fd, MAX_FLOW_FRAME, timeout)? {
            Some(Got::Frame(f)) => Ok(Some(f)),
            Some(Got::Oversize(n)) => Err(io::Error::other(format!("a {n}-byte packet"))),
            None => Ok(None),
        }
    }
}
