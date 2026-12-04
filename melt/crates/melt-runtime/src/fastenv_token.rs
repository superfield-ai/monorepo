//! Where a client's fastenv token comes from, and how it dials the provider with it (feature
//! `fastenv-deploy-token-from-ccsd`).
//!
//! Canonical docs: `melt/docs/design/deploy.md`, "The fastenv token source", and
//! `crates/fastenv/docs/service-seam.md`, "The native deploy token, as implemented".
//!
//! A [`TokenSource`] is a token file or a CCSD static secret. A file is read at every dial, as a renewal
//! replaces it. A secret is released once and then held in memory: it is released again only after the
//! provider refused the token held ([`TOKEN_OVER`]). A release that brought no new token, because it
//! failed or returned the one held, is not asked again for [`RELEASE_PAUSE`], so a client that keeps
//! trying adds few records to the credential manager's journal. Every clone of one source shares the held
//! token, so the clients of one process release it once between them. The token is in no error, `Debug` output,
//! argument, environment variable or file here.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use fastenv::backend::{BackendError, ReadTimeouts, UnixTransport, WireBackend, PROTOCOL_VERSION};
use fastenv::socket_grant::{GRANT_EXPIRED, GRANT_REVOKED, NOT_ENROLLED, TOKEN_AUDIENCE_MISMATCH};
use zeroize::Zeroizing;

/// The refusals that mean a token itself is over: it lapsed, it was revoked, or the principal's
/// enrollment was ended.
pub const TOKEN_OVER: [&str; 3] = [GRANT_EXPIRED, GRANT_REVOKED, NOT_ENROLLED];

/// How long a source waits after a release that brought no new token before it asks again.
pub const RELEASE_PAUSE: Duration = Duration::from_secs(5);

/// Asks the credential manager for the active token. The error names why, and never a value.
pub type Release = dyn Fn() -> Result<Zeroizing<String>, String> + Send + Sync;

/// Where a client's token comes from.
#[derive(Clone)]
pub enum TokenSource {
    /// A token file, read at every dial.
    File(PathBuf),
    /// A CCSD static secret, released and held in memory.
    Ccsd(Arc<CcsdToken>),
}

/// The CCSD static secret `path`, released by the daemon at `socket`, and the token held from it.
pub struct CcsdToken {
    socket: PathBuf,
    path: String,
    release: Box<Release>,
    /// Held while a release is asked for, so two refused clients release once between them.
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    /// Counts the releases, so a client says which token was refused without showing it.
    number: u64,
    /// Replaced only by a release that succeeded.
    token: Option<Zeroizing<String>>,
    /// The provider refused the token held as over.
    refused: bool,
    /// When the last release brought no new token, and why if it failed.
    barren: Option<(Instant, Option<String>)>,
}

/// One token taken from a source.
struct Taken {
    token: Zeroizing<String>,
    number: u64,
    /// It was held from an earlier release, so a newer one may exist.
    held_before: bool,
}

impl CcsdToken {
    fn lock(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn release_into(&self, held: &mut Held) -> Result<Taken, String> {
        if let Some((at, why)) = &held.barren {
            if at.elapsed() < RELEASE_PAUSE {
                return match (why, &held.token) {
                    (None, Some(token)) => Ok(Taken {
                        token: token.clone(),
                        number: held.number,
                        held_before: false,
                    }),
                    (why, _) => Err(why.clone().unwrap_or_default()),
                };
            }
        }
        let token = match (self.release)() {
            Ok(token) => token,
            Err(why) => {
                held.barren = Some((Instant::now(), Some(why.clone())));
                return Err(why);
            }
        };
        held.barren = (held.token.as_ref() == Some(&token)).then(|| (Instant::now(), None));
        held.number += 1;
        held.token = Some(token.clone());
        held.refused = false;
        Ok(Taken {
            token,
            number: held.number,
            held_before: false,
        })
    }
}

/// Why a dial gave no connection.
#[derive(Debug)]
pub enum DialError {
    /// There is no token, or the provider's socket cannot be reached.
    Unavailable(String),
    /// The provider refused the connection. `release` says why no other token could be released.
    Refused {
        error: BackendError,
        release: Option<String>,
    },
}

impl fmt::Display for DialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DialError::Unavailable(why) => f.write_str(why),
            DialError::Refused { error, release } => {
                write!(f, "the fastenv service refused the connection: {error}")?;
                match release {
                    Some(why) => write!(f, "; {why}"),
                    None => Ok(()),
                }
            }
        }
    }
}

/// A connection, and which of the source's tokens opened it.
pub(crate) type Dialed = (WireBackend<UnixTransport>, u64);

fn open(socket: &Path, timeouts: Option<ReadTimeouts>, taken: &Taken) -> Result<Dialed, DialError> {
    let t = UnixTransport::connect(socket).map_err(|e| {
        DialError::Unavailable(format!(
            "cannot reach the fastenv service at {}: {e}",
            socket.display()
        ))
    })?;
    let t = match timeouts {
        Some(timeouts) => t.with_read_timeouts(timeouts),
        None => t,
    };
    WireBackend::connect_with_token(t, &[PROTOCOL_VERSION], taken.token.trim())
        .map(|wire| (wire, taken.number))
        .map_err(|error| DialError::Refused {
            error,
            release: None,
        })
}

impl TokenSource {
    /// The CCSD static secret `path` at `socket`, which `release` asks for. Nothing is asked for yet.
    pub fn ccsd(
        socket: PathBuf,
        path: String,
        release: impl Fn() -> Result<Zeroizing<String>, String> + Send + Sync + 'static,
    ) -> TokenSource {
        TokenSource::Ccsd(Arc::new(CcsdToken {
            socket,
            path,
            release: Box::new(release),
            held: Mutex::default(),
        }))
    }

    /// Release a CCSD token now, if none is held. A file is not read here: it is read at each dial.
    pub fn hold(&self) -> Result<(), String> {
        match self {
            TokenSource::File(_) => Ok(()),
            TokenSource::Ccsd(_) => self.take().map(drop),
        }
    }

    /// The token to dial with: the file's content now, or the one held, released first if there is none.
    fn take(&self) -> Result<Taken, String> {
        match self {
            TokenSource::File(file) => std::fs::read_to_string(file)
                .map(|text| Taken {
                    token: Zeroizing::new(text),
                    number: 0,
                    held_before: false,
                })
                .map_err(|e| format!("cannot read the job token {}: {e}", file.display())),
            TokenSource::Ccsd(c) => {
                let mut held = c.lock();
                match &held.token {
                    Some(token) => Ok(Taken {
                        token: token.clone(),
                        number: held.number,
                        held_before: true,
                    }),
                    None => c.release_into(&mut held),
                }
            }
        }
    }

    /// Get the token that follows the refused one, `number`: the file is read again, and a secret is
    /// released again unless another client of this source has since released one the provider has not
    /// refused. A release that fails leaves the held token as it was.
    pub(crate) fn renew(&self, number: u64) -> Result<(), String> {
        match self {
            TokenSource::File(_) => Ok(()),
            TokenSource::Ccsd(c) => {
                let mut held = c.lock();
                if held.number != number && !held.refused {
                    return Ok(());
                }
                c.release_into(&mut held).map(drop)
            }
        }
    }

    /// Whether `error` says the token of a connection from this source is over, so one with the next
    /// token is worth making. A file is reread after `grant-expired` only, as before.
    pub(crate) fn is_over(&self, error: &BackendError) -> bool {
        let BackendError::Refused(r) = error else {
            return false;
        };
        match self {
            TokenSource::File(_) => r.reason == GRANT_EXPIRED,
            TokenSource::Ccsd(_) => TOKEN_OVER.contains(&r.reason.as_str()),
        }
    }

    /// One connection with the token the source has now, with no second try.
    pub(crate) fn dial_once(
        &self,
        socket: &Path,
        timeouts: Option<ReadTimeouts>,
    ) -> Result<Dialed, DialError> {
        let taken = self.take().map_err(DialError::Unavailable)?;
        self.open_with(socket, timeouts, &taken)
    }

    /// Connect with `taken`, and note a refusal that says the token held is over.
    fn open_with(
        &self,
        socket: &Path,
        timeouts: Option<ReadTimeouts>,
        taken: &Taken,
    ) -> Result<Dialed, DialError> {
        let dialed = open(socket, timeouts, taken);
        if let (TokenSource::Ccsd(c), Err(DialError::Refused { error, .. })) = (self, &dialed) {
            if self.is_over(error) {
                let mut held = c.lock();
                if held.number == taken.number {
                    held.refused = true;
                }
            }
        }
        dialed
    }

    /// Connect to the provider at `socket`. A held CCSD token the provider refuses as over is released
    /// again, and the connection is tried once more with the new one.
    pub(crate) fn dial(
        &self,
        socket: &Path,
        timeouts: Option<ReadTimeouts>,
    ) -> Result<Dialed, DialError> {
        let taken = self.take().map_err(DialError::Unavailable)?;
        match self.open_with(socket, timeouts, &taken) {
            Err(DialError::Refused { error, .. }) if taken.held_before && self.is_over(&error) => {
                match self.renew(taken.number) {
                    Ok(()) => self.dial_once(socket, timeouts),
                    Err(why) => Err(DialError::Refused {
                        error,
                        release: Some(why),
                    }),
                }
            }
            other => other,
        }
    }

    /// Why the provider says this process's token is over, asked on a new connection: the provider admits
    /// its first line only for a live token. `None` for every other answer, a provider that cannot be
    /// reached included. A CCSD source asks with the held token, so a live one releases nothing.
    ///
    /// A CCSD token the provider refuses as bound elsewhere (another process, or an earlier start of the
    /// server) is over for this one too, and it is not released again. A file in that state is left to
    /// the next read.
    pub fn refusal(&self, socket: &Path, timeouts: ReadTimeouts) -> Option<String> {
        let Err(DialError::Refused {
            error: BackendError::Refused(r),
            release,
        }) = self.dial(socket, Some(timeouts))
        else {
            return None;
        };
        match self {
            TokenSource::Ccsd(c) if r.reason == TOKEN_AUDIENCE_MISMATCH => Some(format!(
                "{}; the token released from {} is bound to another process or to an earlier start of fastenv serve. Each process needs a path of its own",
                r.reason, c.path
            )),
            _ if TOKEN_OVER.contains(&r.reason.as_str()) => Some(match release {
                Some(why) => format!("{}; {why}", r.reason),
                None => r.reason,
            }),
            _ => None,
        }
    }
}

impl PartialEq for TokenSource {
    /// Two sources are equal when they name the same place. The held token is not compared.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (TokenSource::File(a), TokenSource::File(b)) => a == b,
            (TokenSource::Ccsd(a), TokenSource::Ccsd(b)) => {
                (&a.socket, &a.path) == (&b.socket, &b.path)
            }
            _ => false,
        }
    }
}

impl Eq for TokenSource {}

impl fmt::Debug for TokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenSource::File(file) => f.debug_tuple("File").field(file).finish(),
            TokenSource::Ccsd(c) => f
                .debug_struct("Ccsd")
                .field("socket", &c.socket)
                .field("path", &c.path)
                .finish_non_exhaustive(),
        }
    }
}
