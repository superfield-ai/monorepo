// relay_stream.rs — the framed carry of a reused stream pair (feature
// `fastenv-relay-pairs-reused-after-close`).
//
// Canonical docs: crates/fastenv/docs/service-seam.md ("The bounded TCP relay,
// as implemented", "Reused stream pairs").
//
// A pair that is reused never says "this connection is over" by closing. After
// the open and its reply, each side writes frames: one kind byte, a four byte
// big-endian length, then the payload.
//
//   - `DATA` carries 1 to `MAX_BUFFER_BYTES` payload bytes.
//   - `HALF_CLOSE` is empty: the sender's TCP input ended, so the receiver
//     shuts down the write side of its own TCP connection.
//   - `END` is empty and is the sender's last frame for this connection. A side
//     that gets `END` before both half-closes crossed closes its TCP
//     connection. Each side sends exactly one.
//
// The pair is free once a side has both written its `END` and read the other's.
// Nothing is read past that `END`, so no byte of one connection can reach the
// next. Any other frame, and an end of file, spends the pair.

use super::*;

const DATA: u8 = 1;
const HALF_CLOSE: u8 = 2;
const END: u8 = 3;
const HEADER: usize = 5;

fn header(kind: u8, len: usize) -> [u8; HEADER] {
    let l = (len as u32).to_be_bytes();
    [kind, l[0], l[1], l[2], l[3]]
}

fn malformed(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

/// One nonblocking read of a pair. `Ok(None)` is nothing to read yet; an end of
/// file is an error, because a reused pair never ends by closing.
fn recv_now(fd: RawFd, buf: &mut [u8]) -> io::Result<Option<usize>> {
    // SAFETY: a receive into a valid slice.
    let n = unsafe {
        libc::recv(
            fd,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len(),
            libc::MSG_DONTWAIT,
        )
    };
    match n {
        0 => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
        n if n > 0 => Ok(Some(n as usize)),
        _ => retry_later(io::Error::last_os_error()),
    }
}

/// One nonblocking write to a socket. `Ok(None)` is no room yet.
fn send_now(fd: RawFd, buf: &[u8]) -> io::Result<Option<usize>> {
    // SAFETY: a send from a valid slice.
    let n = unsafe {
        libc::send(
            fd,
            buf.as_ptr().cast(),
            buf.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        )
    };
    if n >= 0 {
        Ok(Some(n as usize))
    } else {
        retry_later(io::Error::last_os_error())
    }
}

fn retry_later(e: io::Error) -> io::Result<Option<usize>> {
    match e.kind() {
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => Ok(None),
        _ => Err(e),
    }
}

fn shut(fd: RawFd, how: libc::c_int) {
    // SAFETY: a shutdown of a descriptor the caller holds open.
    unsafe { libc::shutdown(fd, how) };
}

/// What one read of the incoming frames found.
enum Got {
    Data(usize),
    HalfClose,
    End,
    /// A frame is not complete yet.
    Pending,
}

/// The reading half of one connection on a pair. It reads exactly one frame at a
/// time and never past it.
#[derive(Default)]
pub(super) struct Incoming {
    header: [u8; HEADER],
    have: usize,
    /// Payload bytes of the current `DATA` frame still to read.
    left: usize,
    half: bool,
    end: bool,
    /// A malformed frame was read. Nothing after it can be trusted, so this
    /// connection never ends cleanly and its pair is spent.
    broken: bool,
}

impl Incoming {
    fn read(&mut self, fd: RawFd, buf: &mut [u8]) -> io::Result<Got> {
        if self.left > 0 {
            let want = self.left.min(buf.len());
            let Some(n) = recv_now(fd, &mut buf[..want])? else {
                return Ok(Got::Pending);
            };
            self.left -= n;
            return Ok(Got::Data(n));
        }
        let Some(n) = recv_now(fd, &mut self.header[self.have..])? else {
            return Ok(Got::Pending);
        };
        self.have += n;
        if self.have < HEADER {
            return Ok(Got::Pending);
        }
        self.have = 0;
        let [kind, a, b, c, d] = self.header;
        let len = u32::from_be_bytes([a, b, c, d]) as usize;
        match (kind, len) {
            (DATA, 1..) if len as u64 <= MAX_BUFFER_BYTES && !self.half => {
                self.left = len;
                Ok(Got::Pending)
            }
            (HALF_CLOSE, 0) if !self.half => {
                self.half = true;
                Ok(Got::HalfClose)
            }
            (END, 0) => {
                self.end = true;
                Ok(Got::End)
            }
            _ => {
                self.broken = true;
                Err(malformed("a stream frame is malformed"))
            }
        }
    }

    /// Read payload bytes within `deadline`, for the daemon when it reads the
    /// job's side itself: a CONNECT request or a probe's status line. `Ok(0)`
    /// is the other side saying it sends no more.
    pub(super) fn read_by(
        &mut self,
        fd: RawFd,
        buf: &mut [u8],
        deadline: Instant,
    ) -> io::Result<usize> {
        loop {
            if self.half || self.end {
                return Ok(0);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            if !poll_in(fd, left)? {
                continue;
            }
            if let Got::Data(n) = self.read(fd, buf)? {
                return Ok(n);
            }
        }
    }
}

/// Write `bytes` as one `DATA` frame.
pub(super) fn send_data(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
    let mut out = header(DATA, bytes.len()).to_vec();
    out.extend_from_slice(bytes);
    write_all(fd, &out)
}

/// How one connection is to be carried over its pair.
#[derive(Default)]
pub(super) struct Carry<'a> {
    /// The reading state, when the caller already read from this connection.
    pub(super) incoming: Incoming,
    /// Bytes sent to the other side of the pair before anything from the peer.
    pub(super) first: Vec<u8>,
    /// A vendor CONNECT tunnel's bounds.
    pub(super) bound: Option<&'a TunnelBound<'a>>,
    /// How long the other side has to answer an `END` before the pair is spent.
    /// `None` waits as long as the relay lives.
    pub(super) drain: Option<Duration>,
    /// [`Defeat::ReturnBeforeEnd`]: hand the pair back as soon as the peer's
    /// input ends, with the other side's frames still to come.
    pub(super) return_before_end: bool,
}

/// What carrying one connection did.
pub(super) struct Done {
    pub(super) carried: Carried,
    /// The tunnel bound that ended it.
    pub(super) ended: Option<&'static str>,
    /// Both `END` frames crossed, so the pair is free for the next connection.
    pub(super) clean: bool,
}

/// Carry one TCP connection `peer` over the pair `slot`, with one bounded
/// buffer per direction, until both sides said `END`. With no `peer` there is
/// nothing to carry: what arrives is dropped and the connection is ended.
/// `to_destination` counts bytes delivered to `peer`, `to_job` bytes sent on
/// the pair. The caller owns both descriptors.
pub(super) fn carry(slot: RawFd, peer: Option<RawFd>, cap: usize, how: Carry<'_>) -> Done {
    let cap = cap.clamp(MIN_BUFFER_BYTES as usize, MAX_BUFFER_BYTES as usize);
    let Carry {
        mut incoming,
        first,
        mut bound,
        drain,
        return_before_end,
    } = how;
    let mut done = Done {
        carried: Carried::default(),
        ended: None,
        clean: false,
    };
    // The frame being written to the pair, and how far it got.
    let mut out: Vec<u8> = Vec::with_capacity(HEADER + cap);
    let mut out_at = 0;
    if !first.is_empty() {
        out.extend_from_slice(&header(DATA, first.len()));
        out.extend_from_slice(&first);
    }
    // The payload being delivered to the peer.
    let mut inb = vec![0u8; cap];
    let (mut in_at, mut in_len) = (0, 0);
    let mut peer_eof = peer.is_none();
    let (mut half_queued, mut half_sent, mut half_applied) = (false, false, false);
    let (mut ending, mut end_queued, mut end_sent) = (peer.is_none(), false, false);
    // Incoming payload is dropped: there is nobody left to give it to.
    let mut sink = peer.is_none();
    let mut taken: u64 = 0;
    let mut last_moved = Instant::now();
    let mut deadline: Option<Instant> = None;
    // End this side's connection now: the peer is closed and `END` follows.
    // A reader that already met a malformed frame carries nothing more. What
    // the caller had to say, such as a refusal by name, is still written.
    if incoming.broken {
        if !out.is_empty() {
            let _ = write_all(slot, &out);
        }
        if let Some(p) = peer {
            shut(p, libc::SHUT_RDWR);
        }
        return done;
    }
    let abort = |ending: &mut bool, sink: &mut bool| {
        *ending = true;
        *sink = true;
        if let Some(p) = peer {
            shut(p, libc::SHUT_RDWR);
        }
    };
    loop {
        // A whole frame is gone.
        if out_at >= out.len() {
            let kind = out.first().copied();
            half_sent |= kind == Some(HALF_CLOSE);
            end_sent |= kind == Some(END);
            out.clear();
            out_at = 0;
        }
        if let Some(bd) = bound {
            let why = (bd.stop)().or_else(|| {
                if taken >= bd.max_bytes && out_at >= out.len() && in_at >= in_len {
                    Some(TUNNEL_BYTES_EXHAUSTED)
                } else if last_moved.elapsed() >= bd.idle {
                    Some(TUNNEL_IDLE)
                } else {
                    None
                }
            });
            if why.is_some() && !ending {
                done.ended = why;
                bound = None;
                // From here, not from `END`: a job that stops reading the pair
                // must not hold it past its bound.
                deadline = Some(Instant::now() + FRAME_TIMEOUT);
                abort(&mut ending, &mut sink);
            }
        }
        if sink {
            in_at = in_len;
        }
        if incoming.half && !half_applied && in_at >= in_len {
            half_applied = true;
            if let Some(p) = peer {
                shut(p, libc::SHUT_WR);
            }
        }
        // The other side ended before both half-closes crossed: its connection
        // broke, so this one is closed too.
        if incoming.end && !(incoming.half && half_sent) && !ending {
            abort(&mut ending, &mut sink);
        }
        if incoming.end || (incoming.half && half_sent) {
            ending = true;
        }
        // The next control frame, if one is due.
        if out.is_empty() {
            if ending && !end_queued {
                end_queued = true;
                out.extend_from_slice(&header(END, 0));
                deadline = deadline.or_else(|| drain.map(|d| Instant::now() + d));
            } else if peer_eof && !half_queued && !ending {
                half_queued = true;
                out.extend_from_slice(&header(HALF_CLOSE, 0));
            }
        }
        if end_sent && incoming.end && in_at >= in_len {
            done.clean = true;
            return done;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        let room = bound.map_or(usize::MAX, |bd| {
            usize::try_from(bd.max_bytes.saturating_sub(taken)).unwrap_or(usize::MAX)
        });
        let mut fds = [
            libc::pollfd {
                fd: slot,
                events: 0,
                revents: 0,
            },
            libc::pollfd {
                fd: peer.unwrap_or(-1),
                events: 0,
                revents: 0,
            },
        ];
        if !incoming.end && in_at >= in_len && (room > 0 || sink) {
            fds[0].events |= libc::POLLIN;
        }
        if out_at < out.len() {
            fds[0].events |= libc::POLLOUT;
        } else if !peer_eof && !ending && room > 0 {
            fds[1].events |= libc::POLLIN;
        }
        if in_at < in_len {
            fds[1].events |= libc::POLLOUT;
        }
        // The pair stays in the set even when nothing is asked of it, so a
        // revocation that shuts it down is seen at once. The peer leaves the
        // set, or its hang-up would be reported on every call.
        if fds[1].events == 0 {
            fds[1].fd = -1;
        }
        let tick = if bound.is_some() || deadline.is_some() {
            100
        } else {
            1_000
        };
        // SAFETY: two valid pollfds.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, tick) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if n == 0 {
            continue;
        }
        let hung = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
        if fds[0].events == 0 && fds[0].revents & hung != 0 {
            break;
        }
        if fds[0].events & libc::POLLIN != 0 && fds[0].revents & (libc::POLLIN | hung) != 0 {
            let want = if sink { cap } else { cap.min(room) };
            match incoming.read(slot, &mut inb[..want]) {
                Ok(Got::Data(got)) => {
                    in_at = 0;
                    in_len = got;
                    if !sink {
                        taken = taken.saturating_add(got as u64);
                        last_moved = Instant::now();
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if fds[0].events & libc::POLLOUT != 0 && fds[0].revents & (libc::POLLOUT | hung) != 0 {
            match send_now(slot, &out[out_at..]) {
                Ok(Some(n)) => {
                    out_at += n;
                    if out.first() == Some(&DATA) && n > 0 {
                        last_moved = Instant::now();
                    }
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
        let Some(p) = peer else { continue };
        if fds[1].events & libc::POLLIN != 0 && fds[1].revents & (libc::POLLIN | hung) != 0 {
            let want = cap.min(
                usize::try_from(bound.map_or(u64::MAX, |bd| bd.max_bytes.saturating_sub(taken)))
                    .unwrap_or(usize::MAX),
            );
            if want > 0 && !ending {
                out.clear();
                out.resize(HEADER + want, 0);
                match read_some(p, &mut out[HEADER..]) {
                    Ok(0) => {
                        out.clear();
                        peer_eof = true;
                        if return_before_end {
                            done.clean = true;
                            return done;
                        }
                        // Gone both ways: nothing more can cross.
                        if sink {
                            ending = true;
                        }
                    }
                    Ok(got) => {
                        out.truncate(HEADER + got);
                        out[..HEADER].copy_from_slice(&header(DATA, got));
                        done.carried.to_job += got as u64;
                        taken = taken.saturating_add(got as u64);
                        last_moved = Instant::now();
                    }
                    Err(_) => {
                        out.clear();
                        abort(&mut ending, &mut sink);
                    }
                }
                out_at = 0;
            }
        }
        if in_at < in_len && fds[1].revents & (libc::POLLOUT | hung) != 0 && !sink {
            match send_now(p, &inb[in_at..in_len]) {
                Ok(Some(n)) => {
                    in_at += n;
                    done.carried.to_destination += n as u64;
                    if n > 0 {
                        last_moved = Instant::now();
                    }
                }
                Ok(None) => {}
                // The peer takes no more. What it still sends is carried, and
                // its end ends the connection.
                Err(_) => {
                    sink = true;
                    if peer_eof {
                        ending = true;
                    }
                }
            }
        }
    }
    // The pair broke, or the other side never answered: it is spent.
    if done.ended.is_none() {
        done.ended = bound.and_then(|bd| (bd.stop)());
    }
    if let Some(p) = peer {
        shut(p, libc::SHUT_RDWR);
    }
    done
}
