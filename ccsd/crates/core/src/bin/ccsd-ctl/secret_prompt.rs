//! The terminal prompt of `ccsd-ctl secret store` (feature
//! `ccsd-ctl-secret-store-from-stdin`, plan owner decision of 30 November
//! 2026). The value is read to its end of input, as a pipe is, so a key of
//! several lines can be pasted.
//!
//! While the prompt is open, the terminal is not in line mode:
//!
//! * Nothing is echoed, a newline included. Input that arrives before the
//!   prompt was echoed by the terminal when it arrived, and is then refused.
//! * No line is cut. Line mode silently drops what passes 4095 bytes.
//! * Ctrl-D is a byte, and the only end of input. A closed terminal therefore
//!   never looks like the end of a value.
//! * Ctrl-C, Ctrl-\ and Ctrl-Z are bytes too, and end the prompt with nothing
//!   taken. Signals sent to the process are blocked and read from a signalfd,
//!   so none arrives between a check and a blocking read.
//! * Before it returns, the prompt reads on until the terminal is silent, for
//!   at most 10 seconds after the input ended, so a line that arrives by then
//!   is not left for the shell. A panic and a failed [`Prompt::open`] do not
//!   wait.
//! * Dropping [`Prompt`], in a panic too, puts the settings back and flushes
//!   the terminal's input. A flush alone can leave part of a large paste
//!   queued.
//!
//! A Ctrl-D byte inside a paste, with half a second of silence after it, ends
//! the value there, and the cut value is taken. The architecture document,
//! "The operator's command", lists what the prompt does not cover.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use ccsd_core::operator_import::{read_all, MAX_STATIC_SECRET_LEN};
use zeroize::Zeroizing;

use super::Failure;

/// How long the terminal must be silent after the input ended.
const QUIET_MS: i32 = 500;
/// The longest the prompt discards input that does not stop.
const DRAIN_LIMIT: Duration = Duration::from_secs(10);
/// Ctrl-D, the end of input.
const END: u8 = 0x04;
/// Ctrl-C, Ctrl-\ and Ctrl-Z.
const INTERRUPT_KEYS: [u8; 3] = [0x03, 0x1c, 0x1a];
/// The signals that end the prompt. `SIGCONT` is one: a command that was
/// stopped may have lost the terminal's settings.
const SIGNALS: [libc::c_int; 9] = [
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGTSTP,
    libc::SIGCONT,
    libc::SIGALRM,
    libc::SIGUSR1,
    libc::SIGUSR2,
];

const EARLY: &str = "input arrived before the prompt, so its start may be missing: \
                     paste the value after the prompt";
const INTERRUPTED: &str = "interrupted at the prompt";
const CLOSED: &str = "the terminal closed before the value was taken";
const CONTROL: &str = "the input holds a control character, such as a backspace or an arrow \
                       key: the prompt edits nothing (not shown)";
const AFTER_END: &str = "input arrived after Ctrl-D, so the value may not be whole (not shown)";
const STILL_ARRIVING: &str = "input did not stop after the value ended";

/// What one wait on the terminal saw.
enum Event {
    Input(usize),
    Silence,
    Signal(u32),
    Closed,
}

/// The prompt's settings, from the terminal's own.
fn quiet_settings(mut t: libc::termios) -> libc::termios {
    t.c_iflag &= !(libc::IGNBRK
        | libc::BRKINT
        | libc::PARMRK
        | libc::ISTRIP
        | libc::INLCR
        | libc::IGNCR
        | libc::IXON
        | libc::IUCLC);
    // A terminal sends a carriage return for each line break.
    t.c_iflag |= libc::ICRNL;
    t.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
    t.c_cc[libc::VMIN] = 1;
    t.c_cc[libc::VTIME] = 0;
    t
}

/// A terminal in the prompt's settings. Dropping it puts back the settings and
/// the signal mask.
struct Prompt {
    fd: RawFd,
    saved: libc::termios,
    mask: libc::sigset_t,
    signals: OwnedFd,
}

impl Prompt {
    fn open(fd: RawFd) -> Result<Prompt, String> {
        let failed = |what: &str| {
            format!(
                "cannot {what}: {}; nothing was read",
                std::io::Error::last_os_error()
            )
        };
        // SAFETY: a zeroed termios is a valid out-parameter for tcgetattr.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `saved` is valid for writing.
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(failed("read the terminal settings"));
        }
        // SAFETY: zeroed signal sets are valid out-parameters.
        let (mut set, mut mask): (libc::sigset_t, libc::sigset_t) =
            unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        // SAFETY: `set` is valid for writing and every signal number exists.
        unsafe {
            libc::sigemptyset(&mut set);
            for signal in SIGNALS {
                libc::sigaddset(&mut set, signal);
            }
        }
        // SAFETY: `set` is initialised.
        let signals = unsafe { libc::signalfd(-1, &set, libc::SFD_CLOEXEC) };
        if signals < 0 {
            return Err(failed("watch for signals"));
        }
        // SAFETY: signalfd returned a new descriptor that nothing else owns.
        let signals = unsafe { OwnedFd::from_raw_fd(signals) };
        // SAFETY: both sets are valid.
        if unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut mask) } != 0 {
            return Err(failed("block signals"));
        }
        let prompt = Prompt {
            fd,
            saved,
            mask,
            signals,
        };
        let quiet = quiet_settings(saved);
        // SAFETY: as above.
        let mut now: libc::termios = unsafe { std::mem::zeroed() };
        // TCSANOW, not TCSAFLUSH: input that arrived early is kept and seen, so
        // a value is never taken without its start. tcsetattr succeeds when any
        // one change was made, so the result is read back.
        // SAFETY: `quiet` is a valid termios and `now` is valid for writing.
        let set = unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, &quiet) == 0 && libc::tcgetattr(fd, &mut now) == 0
        };
        if !set || now.c_lflag != quiet.c_lflag || now.c_iflag != quiet.c_iflag {
            return Err(failed("turn off echo on the terminal"));
        }
        Ok(prompt)
    }

    /// Whether input is waiting now.
    fn pending(&self) -> bool {
        let mut p = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut p, 1, 0) > 0 }
    }

    /// Waits for a signal or input, for `timeout_ms` (-1: with no limit), and
    /// reads the input into `buf`. A signal is reported first.
    fn wait(&self, buf: &mut [u8], timeout_ms: i32) -> Event {
        let watch = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let mut fds = [watch(self.signals.as_raw_fd()), watch(self.fd)];
            // SAFETY: two valid pollfds.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
            if ready == 0 {
                return Event::Silence;
            }
            let n = if ready < 0 {
                -1
            } else if fds[0].revents != 0 {
                // SAFETY: a zeroed siginfo is a valid out-parameter.
                let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
                let size = std::mem::size_of_val(&info);
                // SAFETY: `info` is valid for `size` bytes.
                let n = unsafe {
                    libc::read(
                        self.signals.as_raw_fd(),
                        std::ptr::from_mut(&mut info).cast(),
                        size,
                    )
                };
                return if usize::try_from(n) == Ok(size) {
                    Event::Signal(info.ssi_signo)
                } else {
                    Event::Closed
                };
            } else {
                // SAFETY: `buf` is valid for its length.
                unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) }
            };
            match usize::try_from(n) {
                Ok(0) => return Event::Closed,
                Ok(n) => return Event::Input(n),
                Err(_) => {
                    let kind = std::io::Error::last_os_error().kind();
                    if !matches!(kind, ErrorKind::Interrupted | ErrorKind::WouldBlock) {
                        return Event::Closed;
                    }
                }
            }
        }
    }
}

impl Drop for Prompt {
    fn drop(&mut self) {
        // SAFETY: restores what `open` read. TCSAFLUSH discards the input the
        // terminal's line discipline holds, not what still waits behind it, so
        // only `Typed::finish` leaves nothing queued. A signal still pending is
        // delivered when the mask is put back, before anything is sent.
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.saved);
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.mask, std::ptr::null_mut());
        }
    }
}

/// The typed value as [`read_all`] reads it: the bytes before the first Ctrl-D.
struct Typed<'a> {
    prompt: &'a Prompt,
    ended: bool,
    /// Why nothing is taken, whatever was read. The first reason is kept.
    fault: Option<String>,
}

impl Typed<'_> {
    fn fail(&mut self, why: &str) {
        self.fault.get_or_insert_with(|| why.to_string());
    }

    /// A fault after which no end of input is waited for.
    fn stop(&mut self, why: &str) {
        self.fail(why);
        self.ended = true;
    }

    /// Reads on to the end of input, and then until the terminal is silent or
    /// [`DRAIN_LIMIT`] passed.
    fn finish(&mut self) {
        let mut rest = Zeroizing::new([0u8; 4096]);
        while !self.ended {
            // `read` below never fails.
            let _ = self.read(&mut rest[..]);
        }
        let deadline = Instant::now() + DRAIN_LIMIT;
        while Instant::now() < deadline {
            match self.prompt.wait(&mut rest[..], QUIET_MS) {
                Event::Silence => return,
                Event::Closed => return self.fail(CLOSED),
                Event::Signal(s) => self.fail(&format!("interrupted by signal {s}")),
                // A second Ctrl-D carries nothing.
                Event::Input(n) => {
                    if rest[..n].iter().any(|b| *b != END) {
                        self.fail(AFTER_END);
                    }
                }
            }
        }
        self.fail(STILL_ARRIVING);
    }
}

impl Read for Typed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.ended || buf.is_empty() {
            return Ok(0);
        }
        match self.prompt.wait(buf, -1) {
            Event::Input(n) => {
                for (i, b) in buf[..n].iter().enumerate() {
                    match *b {
                        END => {
                            self.ended = true;
                            if buf[i + 1..n].iter().any(|b| *b != END) {
                                self.fail(AFTER_END);
                            }
                            return Ok(i);
                        }
                        key if INTERRUPT_KEYS.contains(&key) => {
                            self.stop(INTERRUPTED);
                            return Ok(0);
                        }
                        // A NUL is `read_all`'s refusal, as for a pipe.
                        b'\n' | b'\t' | 0 => {}
                        1..=31 | 127 => self.fail(CONTROL),
                        _ => {}
                    }
                }
                Ok(n)
            }
            Event::Signal(s) => {
                self.stop(&format!("interrupted by signal {s}"));
                Ok(0)
            }
            // A wait with no limit never reports silence.
            Event::Closed | Event::Silence => {
                self.stop(CLOSED);
                Ok(0)
            }
        }
    }
}

/// Reads the value of `path` from the terminal on standard input, up to
/// Ctrl-D, under the checks of a pipe. Nothing is taken from an input that was
/// refused or interrupted.
pub(super) fn read(path: &str) -> Result<Zeroizing<Vec<u8>>, Failure> {
    let prompt = Prompt::open(0).map_err(Failure::Core)?;
    let mut typed = Typed {
        prompt: &prompt,
        ended: false,
        fault: None,
    };
    if prompt.pending() {
        typed.fail(EARLY);
    }
    // A terminal that closed takes no text, and `eprint!` would panic.
    let mut screen = std::io::stderr();
    let _ = write!(
        screen,
        "ccsd-ctl: value for {path} (not echoed; end it with Ctrl-D): "
    );
    let _ = screen.flush();
    let value = read_all(&mut typed, MAX_STATIC_SECRET_LEN);
    typed.finish();
    let fault = typed.fault.take();
    drop(prompt);
    let _ = writeln!(screen);
    match (fault, value) {
        (Some(why), _) => Err(Failure::Core(format!("{why}; nothing changed"))),
        (None, Err(why)) => Err(Failure::Usage(format!("{why}; nothing changed"))),
        (None, Ok(value)) => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(fd: RawFd) -> (libc::tcflag_t, libc::tcflag_t, [libc::cc_t; libc::NCCS]) {
        // SAFETY: a zeroed termios is a valid out-parameter for tcgetattr.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `t` is valid for writing.
        assert_eq!(unsafe { libc::tcgetattr(fd, &mut t) }, 0);
        (t.c_iflag, t.c_lflag, t.c_cc)
    }

    fn blocked(signal: libc::c_int) -> bool {
        // SAFETY: a zeroed set is a valid out-parameter, and a null new set
        // only reads the mask.
        unsafe {
            let mut now: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut now);
            libc::sigismember(&now, signal) == 1
        }
    }

    #[test]
    fn a_panic_in_the_prompt_puts_the_terminal_and_the_signal_mask_back() {
        let (mut controller, mut terminal) = (-1, -1);
        // SAFETY: both out-parameters are valid and the rest may be null.
        let opened = unsafe {
            libc::openpty(
                &mut controller,
                &mut terminal,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(opened, 0);
        // SAFETY: openpty returned two descriptors that nothing else owns.
        let _owned = unsafe {
            (
                OwnedFd::from_raw_fd(controller),
                OwnedFd::from_raw_fd(terminal),
            )
        };
        let before = settings(terminal);
        assert!(!blocked(libc::SIGTERM));
        let panicked = std::panic::catch_unwind(|| {
            let _prompt = Prompt::open(terminal).unwrap();
            assert_eq!(settings(terminal).1 & (libc::ECHO | libc::ICANON), 0);
            assert!(blocked(libc::SIGTERM));
            panic!("a panic while the prompt is open");
        });
        assert!(panicked.is_err());
        assert!(settings(terminal) == before, "the settings differ");
        assert!(!blocked(libc::SIGTERM));
    }
}
