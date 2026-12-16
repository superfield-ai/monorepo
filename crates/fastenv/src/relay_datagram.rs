// relay_datagram.rs — the relay's datagram classes: how a job in the grant
// namespace reaches one declared UDP peer, such as the API server's QUIC queue
// API, and how a host client reaches a declared UDP port of a job, without a
// general UDP socket, a route or a resolver.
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
//
// `datagram_ingress` (`fastenv-relay-carries-quic-into-a-job`) is the same
// path inward: the daemon binds one declared host loopback UDP port, and each
// client address is one flow on one of `max_flows` setup-time pairs. The agent
// gives each flow its own socket toward the declared job port, so the server
// sees one source port per client, and a reply goes to that flow's client only.
// The bounds, revocation and expiry above hold for every flow. An ended flow's
// pair takes the next new flow, after both sides have written an end frame on
// it, so no packet of one flow reaches the next client.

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
/// `datagram_ingress` only: a new flow takes the pair. The body is the relay's
/// own open frame.
const KIND_OPEN: u8 = 2;

/// How often a live flow re-reads the grant. Revocation and expiry reach a
/// flow within one tick.
const TICK: Duration = Duration::from_millis(20);

/// The longest packet frame on a pair, set by its two-byte length.
const MAX_FLOW_FRAME: usize = u16::MAX as usize;

fn flow_frame(kind: u8, body: &[u8]) -> io::Result<Vec<u8>> {
    if body.len() > MAX_FLOW_FRAME {
        return Err(io::Error::other("flow frame too large"));
    }
    let mut out = Vec::with_capacity(3 + body.len());
    out.push(kind);
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

fn write_flow_frame(fd: RawFd, kind: u8, body: &[u8]) -> io::Result<()> {
    write_all(fd, &flow_frame(kind, body)?)
}

fn end_body(r: &Refusal) -> io::Result<Vec<u8>> {
    let body = serde_json::to_vec(r).map_err(io::Error::other)?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(io::Error::other("end frame too large"));
    }
    Ok(body)
}

fn write_end(fd: RawFd, r: &Refusal) -> io::Result<()> {
    write_flow_frame(fd, KIND_END, &end_body(r)?)
}

/// What one read off a pair found.
enum Got {
    Frame(FlowFrame),
    /// A packet longer than the cap, read and discarded whole.
    Oversize(usize),
    /// A `datagram_ingress` flow opening on the pair.
    Open(Vec<u8>),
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
        KIND_OPEN => Ok(Some(Got::Open(body))),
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
        if self.inner.clock.now_ms() >= self.expires_unix_ms() {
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
                    Ok(Some(Got::Frame(FlowFrame::End(_)) | Got::Open(_))) => {
                        break FLOW_FRAME_MALFORMED
                    }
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
        // Exit the whole agent: a live sibling would keep the process up so the
        // parent could not see the failure and retry (same as the TCP listen).
        // SAFETY: the agent is a forked process; exit without atexit handlers.
        unsafe { libc::_exit(1) };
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
    while let Ok((from_daemon, from_job)) = poll_two(fd, sock.as_raw_fd(), Duration::from_secs(1)) {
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

// ---- datagram ingress: host loopback into the job ------------------------------

/// The most packets read off the host socket between two looks at the pairs.
const HOST_BURST: usize = 64;

/// What one `datagram_ingress` pair is doing.
enum SlotFlow {
    /// No flow: the next new client takes the pair.
    Free,
    /// One client's flow.
    Live {
        client: SocketAddr,
        count: u64,
        last: Instant,
    },
    /// The daemon ended the flow and waits for the agent's end frame, so a
    /// packet the job sent before the end reaches no later client.
    Ending,
    /// The agent is gone, or broke the framing. The pair is never used again.
    Dead,
}

/// The daemon's half of one `datagram_ingress` pair. It never blocks: what the
/// pair cannot take now waits in `out`, and a frame is read as its bytes come.
struct IngressSlot {
    at: usize,
    fd: RawFd,
    flow: SlotFlow,
    inbuf: Vec<u8>,
    /// Bytes of an oversized packet still to discard.
    skip: usize,
    out: Vec<u8>,
}

impl IngressSlot {
    /// Write what waits. An error other than a full pair means the agent is gone.
    fn flush(&mut self) -> io::Result<()> {
        while !self.out.is_empty() {
            // SAFETY: a send of a valid slice on a descriptor the relay owns.
            let n = unsafe {
                libc::send(
                    self.fd,
                    self.out.as_ptr().cast(),
                    self.out.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                return match e.kind() {
                    io::ErrorKind::WouldBlock => Ok(()),
                    io::ErrorKind::Interrupted => continue,
                    _ => Err(e),
                };
            }
            self.out.drain(..n as usize);
        }
        Ok(())
    }

    /// Take the next whole frame out of `inbuf`.
    fn next_frame(&mut self, cap: usize) -> Option<(u8, Option<Vec<u8>>)> {
        let drop = self.skip.min(self.inbuf.len());
        self.inbuf.drain(..drop);
        self.skip -= drop;
        if self.inbuf.len() < 3 {
            return None;
        }
        let kind = self.inbuf[0];
        let n = u16::from_be_bytes([self.inbuf[1], self.inbuf[2]]) as usize;
        if kind == KIND_PACKET && n > cap {
            self.inbuf.drain(..3);
            self.skip = n;
            return Some((kind, None));
        }
        if self.inbuf.len() < 3 + n {
            return None;
        }
        let body = self.inbuf[3..3 + n].to_vec();
        self.inbuf.drain(..3 + n);
        Some((kind, Some(body)))
    }
}

/// One `datagram_ingress` endpoint as its thread serves it.
struct Ingress {
    relay: Relay,
    e: usize,
    sock: UdpSocket,
    name: String,
    cap: usize,
    max_packets: u64,
    idle: Duration,
    buffer: usize,
    slots: Vec<IngressSlot>,
}

impl Ingress {
    /// Count the live flow of slot `i` as ended, and hold the pair until the
    /// agent answers. Returns what the end frame says, when there was a flow.
    fn finish(&mut self, i: usize, why: &'static str) -> Option<Refusal> {
        let s = &mut self.slots[i];
        let SlotFlow::Live { client, count, .. } = s.flow else {
            return None;
        };
        s.flow = SlotFlow::Ending;
        self.relay.mark_live(self.e, s.at, false);
        let mut g = self
            .relay
            .inner
            .stats
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        g.live = g.live.saturating_sub(1);
        *g.flow_ends.entry(why.to_owned()).or_default() += 1;
        Some(refuse(
            why,
            &format!(
                "the flow of endpoint {:?} from {client} ended after {count} packets",
                self.name
            ),
        ))
    }

    /// End the flow on slot `i`, if it has one, and tell the agent.
    fn end(&mut self, i: usize, why: &'static str) {
        let Some(end) = self.finish(i, why) else {
            return;
        };
        let s = &mut self.slots[i];
        // The end frame is always queued: one per flow, so `out` stays bounded.
        let sent = end_body(&end)
            .and_then(|b| flow_frame(KIND_END, &b))
            .and_then(|f| {
                s.out.extend_from_slice(&f);
                s.flush()
            });
        if sent.is_err() {
            self.lose(i, FLOW_JOB_CLOSED);
        }
    }

    /// The pair of slot `i` is gone. A relay that is closing or revoked ends
    /// its flow for that reason; otherwise the agent is gone.
    fn lose(&mut self, i: usize, why: &'static str) {
        if matches!(self.slots[i].flow, SlotFlow::Dead) {
            return;
        }
        let stop = self.relay.flow_stop();
        self.finish(i, stop.unwrap_or(why));
        self.slots[i].flow = SlotFlow::Dead;
        if stop.is_none() {
            self.relay.inner.agent_gone.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Queue `frames` toward the job, or drop them whole when the pair holds
    /// as much as the endpoint's buffer. True when they were taken.
    fn queue(&mut self, i: usize, frames: &[u8]) -> bool {
        let s = &mut self.slots[i];
        if s.flush().is_err() {
            self.lose(i, FLOW_JOB_CLOSED);
            return false;
        }
        if !s.out.is_empty() && s.out.len() + frames.len() > self.buffer {
            self.relay.note_dropped(FLOW_PAIR_FULL);
            return false;
        }
        s.out.extend_from_slice(frames);
        if s.flush().is_err() {
            self.lose(i, FLOW_JOB_CLOSED);
            return false;
        }
        true
    }

    /// One packet a host client sent to the declared port.
    fn host_packet(&mut self, client: SocketAddr, packet: &[u8]) {
        // The grant is read right before a byte reaches the job.
        if let Some(why) = self.relay.flow_stop() {
            self.relay.note_dropped(why);
            return;
        }
        let budgeted = self.relay.flow_budgeted();
        let Ok(data) = flow_frame(KIND_PACKET, packet) else {
            return;
        };
        let held = self
            .slots
            .iter()
            .position(|s| matches!(s.flow, SlotFlow::Live { client: c, .. } if c == client));
        if let Some(i) = held {
            if let SlotFlow::Live { count, .. } = self.slots[i].flow {
                if budgeted && count >= self.max_packets {
                    self.relay.note_dropped(FLOW_PACKETS_EXHAUSTED);
                    self.end(i, FLOW_PACKETS_EXHAUSTED);
                    return;
                }
            }
            if self.queue(i, &data) {
                self.carried(i, false, packet.len());
            }
            return;
        }
        // A new flow is admitted exactly as an open is.
        if let Err(r) = self.relay.admit() {
            self.relay.note_dropped(reason_of(&r).unwrap_or("refused"));
            self.relay.note_refusal(&r);
            return;
        }
        let Some(i) = self
            .slots
            .iter()
            .position(|s| matches!(s.flow, SlotFlow::Free))
        else {
            self.relay.note_dropped(FLOWS_BUSY);
            return;
        };
        let id = self.relay.inner.endpoints[self.e].id;
        let Ok(mut frames) = serde_json::to_vec(&Open::of(&id, 0))
            .map_err(io::Error::other)
            .and_then(|b| flow_frame(KIND_OPEN, &b))
        else {
            return;
        };
        frames.extend_from_slice(&data);
        if !self.queue(i, &frames) {
            return;
        }
        self.slots[i].flow = SlotFlow::Live {
            client,
            count: 0,
            last: Instant::now(),
        };
        self.relay.note_open(&format!("job:{}", self.name));
        self.relay.mark_live(self.e, self.slots[i].at, true);
        self.carried(i, false, packet.len());
    }

    /// Count one packet carried on the live flow of slot `i`.
    fn carried(&mut self, i: usize, from_job: bool, len: usize) {
        if let SlotFlow::Live { count, last, .. } = &mut self.slots[i].flow {
            *count += 1;
            *last = Instant::now();
            self.relay.note_packet(from_job, len);
        }
    }

    /// What the agent wrote on slot `i`.
    fn job_bytes(&mut self, i: usize) {
        let mut chunk = vec![0u8; self.buffer.min(MAX_FLOW_FRAME)];
        let s = &mut self.slots[i];
        // SAFETY: a receive into a valid slice from a descriptor the relay owns.
        let n = unsafe {
            libc::recv(
                s.fd,
                chunk.as_mut_ptr().cast(),
                chunk.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            match io::Error::last_os_error().kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => return,
                _ => return self.lose(i, FLOW_JOB_CLOSED),
            }
        }
        if n == 0 {
            return self.lose(i, FLOW_JOB_CLOSED);
        }
        s.inbuf.extend_from_slice(&chunk[..n as usize]);
        while let Some((kind, body)) = self.slots[i].next_frame(self.cap) {
            match (kind, body) {
                (KIND_PACKET, None) => self.relay.note_dropped(FLOW_PACKET_TOO_LARGE),
                (KIND_PACKET, Some(p)) => self.job_packet(i, &p),
                (KIND_END, _) if matches!(self.slots[i].flow, SlotFlow::Ending) => {
                    self.slots[i].flow = SlotFlow::Free;
                }
                _ => return self.lose(i, FLOW_FRAME_MALFORMED),
            }
            if matches!(self.slots[i].flow, SlotFlow::Dead) {
                return;
            }
        }
    }

    /// One packet from the job, for the client of slot `i` and no other. A
    /// packet of a flow that has ended goes nowhere.
    fn job_packet(&mut self, i: usize, packet: &[u8]) {
        let SlotFlow::Live { client, count, .. } = self.slots[i].flow else {
            return;
        };
        if self.relay.flow_budgeted() && count >= self.max_packets {
            return self.end(i, FLOW_PACKETS_EXHAUSTED);
        }
        if let Some(why) = self.relay.flow_stop() {
            return self.end(i, why);
        }
        if self.sock.send_to(packet, client).is_ok() {
            self.carried(i, true, packet.len());
        }
    }

    /// Serve every flow until the relay closes.
    fn serve(mut self) {
        let mut buf = vec![0u8; self.cap + 1];
        while !self.relay.inner.closed.load(Ordering::SeqCst) {
            let stop = self.relay.flow_stop();
            for i in 0..self.slots.len() {
                let SlotFlow::Live { last, .. } = self.slots[i].flow else {
                    continue;
                };
                if let Some(why) = stop {
                    self.end(i, why);
                } else if self.relay.flow_budgeted() && last.elapsed() >= self.idle {
                    self.end(i, FLOW_IDLE);
                }
            }
            // A negative descriptor is one `poll` skips.
            let mut fds = vec![libc::pollfd {
                fd: self.sock.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            fds.extend(self.slots.iter().map(|s| libc::pollfd {
                fd: if matches!(s.flow, SlotFlow::Dead) {
                    -1
                } else {
                    s.fd
                },
                events: if s.out.is_empty() {
                    libc::POLLIN
                } else {
                    libc::POLLIN | libc::POLLOUT
                },
                revents: 0,
            }));
            // SAFETY: a poll of the valid pollfds in `fds`.
            let n = unsafe {
                libc::poll(
                    fds.as_mut_ptr(),
                    fds.len() as libc::nfds_t,
                    TICK.as_millis() as i32,
                )
            };
            if n <= 0 {
                continue;
            }
            // The pairs first, so a pair an agent has just given back is free
            // for the client waiting on the socket.
            for (i, p) in fds.iter().skip(1).enumerate() {
                if p.revents & libc::POLLOUT != 0 && self.slots[i].flush().is_err() {
                    self.lose(i, FLOW_JOB_CLOSED);
                }
                if p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
                    && !matches!(self.slots[i].flow, SlotFlow::Dead)
                {
                    self.job_bytes(i);
                }
            }
            if fds[0].revents == 0 {
                continue;
            }
            for _ in 0..HOST_BURST {
                match self.sock.recv_from(&mut buf) {
                    Ok((n, _)) if n > self.cap => self.relay.note_dropped(FLOW_PACKET_TOO_LARGE),
                    Ok((n, from)) => self.host_packet(from, &buf[..n]),
                    Err(_) => break,
                }
            }
        }
        // The relay closed: that is the grant's end for every flow still live.
        let why = self.relay.flow_stop().unwrap_or(FLOW_REVOKED);
        for i in 0..self.slots.len() {
            self.end(i, why);
        }
    }
}

impl Relay {
    /// Bind a `datagram_ingress` endpoint's host loopback UDP port and start
    /// the one thread that owns it and every pair of the endpoint.
    pub(super) fn start_datagram_ingress(&self, e: usize) -> Result<(), Refusal> {
        let d = self.inner.endpoints[e].declared.clone();
        let Target::JobDatagram {
            max_packet_bytes,
            max_packets,
            idle_timeout_ms,
            ..
        } = d.to
        else {
            return Err(refuse(
                CLASS_FLOW_MISMATCH,
                &format!("endpoint {:?} is not a datagram_ingress endpoint", d.name),
            ));
        };
        let port = d.listen_port.unwrap_or_default();
        // Loopback only, as for the TCP ingress listener.
        let unbound = |err: io::Error| {
            refuse(
                LISTEN_NOT_LOOPBACK,
                &format!("udp 127.0.0.1:{port} cannot be bound for ingress: {err}"),
            )
        };
        let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
            .map_err(unbound)?;
        sock.set_nonblocking(true).map_err(unbound)?;
        let at = sock.local_addr().map_err(unbound)?;
        let slots = (0..self.inner.endpoints[e].slots.len())
            .filter_map(|s| {
                self.take(e, s).map(|fd| IngressSlot {
                    at: s,
                    fd,
                    flow: SlotFlow::Free,
                    inbuf: Vec::new(),
                    skip: 0,
                    out: Vec::new(),
                })
            })
            .collect();
        let ingress = Ingress {
            relay: self.clone(),
            e,
            sock,
            name: d.name.clone(),
            cap: if self.flow_budgeted() {
                max_packet_bytes as usize
            } else {
                MAX_FLOW_FRAME
            },
            max_packets,
            idle: Duration::from_millis(idle_timeout_ms),
            buffer: d.max_buffer_bytes as usize,
            slots,
        };
        let h = std::thread::Builder::new()
            .name("fastenv-relay-udp-ingress".to_owned())
            .spawn(move || ingress.serve())
            .map_err(|err| refuse(RELAY_BUDGET, &format!("a relay thread: {err}")))?;
        self.inner
            .udp_ingress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((d.name, at, h));
        Ok(())
    }
}

/// The one job socket every flow would share under `Defeat::OneJobSocket`.
/// Unused in a release build, where each flow always has its own.
#[derive(Clone, Default)]
pub(super) struct JobSocket {
    #[cfg(debug_assertions)]
    shared: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<UdpSocket>>>>,
}

/// A new socket inside the job, connected to the endpoint's job port.
fn job_socket(port: u16) -> io::Result<std::sync::Arc<UdpSocket>> {
    let s = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
    s.connect(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))?;
    s.set_nonblocking(true)?;
    Ok(std::sync::Arc::new(s))
}

impl JobSocket {
    /// The socket of one flow, and whether this flow reads it.
    fn of_flow(
        &self,
        e: &AgentEndpoint,
        port: u16,
    ) -> io::Result<(std::sync::Arc<UdpSocket>, bool)> {
        #[cfg(debug_assertions)]
        if e.one_job_socket {
            let mut g = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            // Only the flow that made the one socket reads it: nothing on a
            // shared socket says which client a reply is for.
            if let Some(s) = g.as_ref() {
                return Ok((s.clone(), false));
            }
            let s = job_socket(port)?;
            *g = Some(s.clone());
            return Ok((s, true));
        }
        let _ = e;
        job_socket(port).map(|s| (s, true))
    }
}

/// The agent's half of one `datagram_ingress` pair, inside the job: wait for
/// the daemon to open a flow, give it a socket of its own toward the declared
/// job port, and carry packets until the daemon ends it. Then answer the end,
/// so the daemon knows no packet of this flow is left on the pair, and wait for
/// the next one.
pub(super) fn agent_ingress(e: &AgentEndpoint, fd: RawFd, shared: &JobSocket) {
    let Some(port) = e.job_port else {
        return;
    };
    let cap = e.max_packet_bytes.unwrap_or(MIN_DATAGRAM_BYTES) as usize;
    let mut buf = vec![0u8; cap + 1];
    let mut flow: Option<(std::sync::Arc<UdpSocket>, bool)> = None;
    loop {
        let job_fd = match &flow {
            Some((s, true)) => s.as_raw_fd(),
            // A negative descriptor is one `poll` skips.
            _ => -1,
        };
        let Ok((from_daemon, from_job)) = poll_two(fd, job_fd, Duration::from_secs(1)) else {
            break;
        };
        if from_daemon {
            match read_flow_frame(fd, MAX_FLOW_FRAME, FRAME_TIMEOUT) {
                Ok(Some(Got::Open(body))) => {
                    let named = serde_json::from_slice::<Open>(&body)
                        .ok()
                        .and_then(|o| EndpointId::parse_hex(&o.endpoint));
                    if named != Some(e.endpoint) {
                        eprintln!(
                            "fastenv-relay: {ENDPOINT_MISMATCH}: a flow for another endpoint"
                        );
                        break;
                    }
                    match shared.of_flow(e, port) {
                        Ok(s) => flow = Some(s),
                        Err(err) => eprintln!("fastenv-relay: no udp socket in the job: {err}"),
                    }
                }
                Ok(Some(Got::Frame(FlowFrame::Packet(p)))) => {
                    if let Some((s, _)) = &flow {
                        let _ = s.send(&p);
                    }
                }
                Ok(Some(Got::Frame(FlowFrame::End(r)))) => {
                    flow = None;
                    if write_end(fd, &r).is_err() {
                        break;
                    }
                    continue;
                }
                Ok(Some(Got::Oversize(_))) => {}
                _ => break,
            }
        }
        if from_job {
            if let Some((s, true)) = &flow {
                // A server that is not listening yet answers with ICMP, which a
                // connected socket reports here. The flow goes on.
                if let Ok(n) = s.recv(&mut buf) {
                    // `buf` holds one byte past the bound, so an oversized reply reads as
                    // `cap + 1` bytes. It goes on at that length for the daemon to count as
                    // `flow-packet-too-large` and discard: only the daemon keeps counts.
                    if write_flow_frame(fd, KIND_PACKET, &buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
    }
    // SAFETY: the pair is done; nothing else in the agent holds it.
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
            Some(Got::Open(_)) => Err(io::Error::other(
                "an open frame on a pair the job opens itself",
            )),
            None => Ok(None),
        }
    }
}
