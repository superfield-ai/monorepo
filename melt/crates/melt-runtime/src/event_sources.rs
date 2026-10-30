//! Bounded schedule, webhook and database-event adapters that enqueue through the application API.
//!
//! Plan: melt-scheduler-event-sources. Contract: `docs/design/scheduler.md`, section "Event sources".
//!
//! - An adapter never starts work itself. It enqueues one task per durable source key through
//!   [`EnqueueApi`]. The controller scales workers from the queue as before, so these sources reach a
//!   worker only through the queue.
//! - The queue deduplicates on `(agent_type, idempotency_key)`. Every key here is derived from the source
//!   identity and the event identity (`schedule:<source>:<instant>`, `webhook:<source>:<delivery>`,
//!   `dbevent:<source>:<seq>`), so a restart, a retried delivery or a replayed event cannot queue a second
//!   task. Cursors are an optimisation and a bound. They are not the dedupe authority.
//! - Webhook senders are authenticated by HMAC-SHA256 before anything else. A database-event feed is
//!   authenticated by the identity of its peer before it is read.
//! - Unsupported shapes are refused by the `parse_*` and `check_*` functions, before any state is created.
//!
//! Evidence is advisory: fixture queue API and in-memory feeds in `tests/event_sources.rs`, and the real
//! `melt-queue` over Postgres in `melt-queue/tests/event_sources.rs`. No real webhook listener, timer or
//! database listener process exists. The caller owns the clock, the listener and the timer.

use crate::scheduler::{MissedRuns, TriggerIntent};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

// ---- the application API seam ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct EnqueueRequest {
    pub agent_type: String,
    pub job_type: String,
    pub payload: Value,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnqueueOutcome {
    pub id: String,
    /// False when the key already existed and the existing task was returned.
    pub created: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueError {
    /// The queue refused the task. Retrying the same request will not help.
    Refused(String),
    /// The queue could not be reached or did not answer. The task may or may not exist: retry with the same key.
    Unavailable(String),
}

/// The application enqueue API. The `melt-queue` implementation lives in a crate that may depend on both
/// (`melt-queue` dev-depends on this crate), see `melt-queue/tests/event_sources.rs`.
pub trait EnqueueApi {
    fn enqueue(&self, req: &EnqueueRequest) -> Result<EnqueueOutcome, EnqueueError>;
}

// ---- refusal before publication --------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub trigger: String,
    pub reason: String,
}

fn refuse<T>(trigger: &str, reason: impl Into<String>) -> Result<T, Refused> {
    Err(Refused {
        trigger: trigger.into(),
        reason: reason.into(),
    })
}

/// Source ids become file names and key parts: 1 to 64 of `a-z A-Z 0-9 _ -`.
pub fn valid_source_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A trigger kind name, as an operator would write it. Only three are supported.
pub fn check_kind(kind: &str) -> Result<(), Refused> {
    match kind {
        "schedule" | "webhook" | "database_event" => Ok(()),
        other => refuse(
            other,
            "unsupported trigger kind; supported: schedule, webhook, database_event",
        ),
    }
}

/// Validates the existing intent shapes. An intent that cannot be honoured is refused before publication.
pub fn check_intent(t: &TriggerIntent) -> Result<(), Refused> {
    match t {
        TriggerIntent::Schedule {
            timezone,
            source_id,
            ..
        } => {
            if !valid_source_id(source_id) {
                return refuse("schedule", "invalid source_id");
            }
            parse_timezone(timezone).map(|_| ())
        }
        TriggerIntent::Webhook {
            source_id,
            authenticated_sender,
            ..
        } => {
            if !valid_source_id(source_id) {
                return refuse("webhook", "invalid source_id");
            }
            if authenticated_sender.is_empty() {
                return refuse("webhook", "an unauthenticated webhook source is refused");
            }
            Ok(())
        }
        TriggerIntent::DatabaseEvent {
            source_id,
            durable_cursor,
        } => {
            if !valid_source_id(source_id) {
                return refuse("database_event", "invalid source_id");
            }
            if durable_cursor.parse::<u64>().is_err() {
                return refuse(
                    "database_event",
                    "durable_cursor must be an unsigned sequence number",
                );
            }
            Ok(())
        }
    }
}

/// Every intent must pass before any is published.
pub fn check_intents(all: &[TriggerIntent]) -> Result<(), Refused> {
    all.iter().try_for_each(check_intent)
}

// ---- schedule: timezone and spec -------------------------------------------------------------------

/// Supported timezones: `UTC`, `Z`, and fixed offsets `+HH:MM` / `-HH:MM` (to 14 hours). A named zone has
/// daylight saving rules and needs a timezone database, which is not a dependency: it is refused, never
/// guessed. Returns the offset from UTC in seconds.
pub fn parse_timezone(tz: &str) -> Result<i64, Refused> {
    if tz == "UTC" || tz == "Z" {
        return Ok(0);
    }
    let b = tz.as_bytes();
    if b.len() == 6 && (b[0] == b'+' || b[0] == b'-') && b[3] == b':' {
        if let (Ok(h), Ok(m)) = (tz[1..3].parse::<i64>(), tz[4..6].parse::<i64>()) {
            if h <= 14 && m < 60 && (h < 14 || m == 0) {
                let s = h * 3600 + m * 60;
                return Ok(if b[0] == b'-' { -s } else { s });
            }
        }
        return refuse("schedule", format!("timezone offset out of range: {tz}"));
    }
    refuse(
        "schedule",
        format!(
            "timezone {tz:?} unsupported: only UTC and fixed offsets (no daylight saving rules)"
        ),
    )
}

/// `every <n>s` (aligned to the Unix epoch) or `daily HH:MM` (local time in the source's fixed offset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleSpec {
    Every { secs: u64 },
    DailyAt { hour: u8, minute: u8 },
}

pub fn parse_spec(s: &str) -> Result<ScheduleSpec, Refused> {
    if let Some(n) = s.strip_prefix("every ").and_then(|r| r.strip_suffix('s')) {
        return match n.parse::<u64>() {
            Ok(secs) if (1..=31_536_000).contains(&secs) => Ok(ScheduleSpec::Every { secs }),
            _ => refuse("schedule", "interval must be 1 to 31536000 seconds"),
        };
    }
    if let Some(t) = s.strip_prefix("daily ") {
        if t.len() == 5 && t.as_bytes()[2] == b':' {
            if let (Ok(hour), Ok(minute)) = (t[..2].parse::<u8>(), t[3..].parse::<u8>()) {
                if hour < 24 && minute < 60 {
                    return Ok(ScheduleSpec::DailyAt { hour, minute });
                }
            }
        }
        return refuse("schedule", "daily time must be HH:MM, 00:00 to 23:59");
    }
    refuse(
        "schedule",
        format!(
            "schedule {s:?} unsupported: use `every <n>s` or `daily HH:MM` (no cron expressions)"
        ),
    )
}

/// Hard bound on tasks one run may enqueue, whatever the policy says.
pub const MAX_CATCH_UP: u64 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissedPolicy {
    /// Fire only the most recent missed instant. Older ones are counted and dropped.
    Skip,
    /// Fire the most recent `max` missed instants, oldest first. Older ones are counted and dropped.
    CatchUp { max: u64 },
}

impl MissedPolicy {
    pub fn from_intent(m: &MissedRuns) -> Result<MissedPolicy, Refused> {
        match m {
            MissedRuns::Skip => Ok(MissedPolicy::Skip),
            MissedRuns::CatchUp { max } => {
                if max.get() > MAX_CATCH_UP {
                    refuse("schedule", format!("catch-up max exceeds {MAX_CATCH_UP}"))
                } else {
                    Ok(MissedPolicy::CatchUp { max: max.get() })
                }
            }
        }
    }
}

// ---- durable cursor --------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct CursorFile {
    kind: String,
    cursor: u64,
}

/// Durable per-source position: `source-<id>.json`, written atomically. A file that does not parse is an
/// error and is never reset. A cursor of the wrong kind is an error.
#[derive(Debug)]
pub struct Cursor {
    path: PathBuf,
    state: CursorFile,
    fail_writes: bool,
}

impl Cursor {
    fn open(dir: &Path, id: &str, kind: &str, initial: u64) -> Result<Cursor, SourceError> {
        let path = dir.join(format!("source-{id}.json"));
        match std::fs::read(&path) {
            Ok(b) => {
                let state: CursorFile = serde_json::from_slice(&b)
                    .map_err(|e| SourceError::State(format!("{}: {e}", path.display())))?;
                if state.kind != kind {
                    return Err(SourceError::State(format!(
                        "source {id} was recorded as {}, not {kind}",
                        state.kind
                    )));
                }
                Ok(Cursor {
                    path,
                    state,
                    fail_writes: false,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let c = Cursor {
                    path,
                    state: CursorFile {
                        kind: kind.into(),
                        cursor: initial,
                    },
                    fail_writes: false,
                };
                c.save()?;
                Ok(c)
            }
            Err(e) => Err(SourceError::State(format!("{}: {e}", path.display()))),
        }
    }

    pub fn get(&self) -> u64 {
        self.state.cursor
    }

    /// Test hook: make writes fail.
    pub fn set_write_failure(&mut self, on: bool) {
        self.fail_writes = on;
    }

    fn advance(&mut self, to: u64) -> Result<(), SourceError> {
        if to <= self.state.cursor {
            return Ok(());
        }
        let prev = self.state.cursor;
        self.state.cursor = to;
        if let Err(e) = self.save() {
            self.state.cursor = prev;
            return Err(e);
        }
        Ok(())
    }

    fn save(&self) -> Result<(), SourceError> {
        if self.fail_writes {
            return Err(SourceError::State("injected write failure".into()));
        }
        let tmp = self.path.with_extension("tmp");
        let bytes =
            serde_json::to_vec(&self.state).map_err(|e| SourceError::State(e.to_string()))?;
        {
            use std::io::Write;
            let mut f =
                std::fs::File::create(&tmp).map_err(|e| SourceError::State(e.to_string()))?;
            f.write_all(&bytes)
                .and_then(|_| f.sync_all())
                .map_err(|e| SourceError::State(e.to_string()))?;
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| SourceError::State(e.to_string()))?;
        if let Some(dir) = self.path.parent() {
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    Refused(Refused),
    Enqueue(EnqueueError),
    /// The durable state could not be read or written. Nothing further is enqueued after a failed write.
    State(String),
    /// The feed peer is not the identity the source was configured with. Nothing was read.
    Unauthenticated,
    /// The feed dropped. The cursor is unchanged: reconnect and run again.
    Disconnected(String),
    /// The feed broke its ordering contract.
    Feed(String),
}

impl From<Refused> for SourceError {
    fn from(r: Refused) -> Self {
        SourceError::Refused(r)
    }
}

impl From<EnqueueError> for SourceError {
    fn from(e: EnqueueError) -> Self {
        SourceError::Enqueue(e)
    }
}

fn send(
    api: &dyn EnqueueApi,
    agent_type: &str,
    job_type: &str,
    kind: &str,
    source: &str,
    key: String,
    extra: Value,
) -> Result<EnqueueOutcome, EnqueueError> {
    // Payloads hold opaque ids only (TQ-P-002). Webhook bodies are never copied in.
    let mut payload = json!({ "source_id": source, "source_kind": kind, "source_key": key });
    if let (Some(p), Some(e)) = (payload.as_object_mut(), extra.as_object()) {
        p.extend(e.clone());
    }
    api.enqueue(&EnqueueRequest {
        agent_type: agent_type.into(),
        job_type: job_type.into(),
        payload,
        idempotency_key: key,
    })
}

// ---- schedule source -------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ScheduleConfig {
    pub source_id: String,
    pub agent_type: String,
    pub job_type: String,
    pub timezone: String,
    pub spec: String,
    pub missed: MissedPolicy,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleRun {
    /// Instants (Unix seconds) enqueued this run, oldest first.
    pub fired: Vec<u64>,
    /// Of those, instants the queue already held.
    pub already_queued: Vec<u64>,
    /// Missed instants dropped by the policy.
    pub dropped: u64,
}

#[derive(Debug)]
pub struct ScheduleSource {
    cfg: ScheduleConfig,
    offset: i64,
    spec: ScheduleSpec,
    cursor: Cursor,
}

impl ScheduleSource {
    /// Validates everything, then opens or creates the durable cursor. A new source starts at `now`: it
    /// never back-fills instants from before it was registered.
    pub fn open(dir: &Path, cfg: ScheduleConfig, now: u64) -> Result<ScheduleSource, SourceError> {
        if !valid_source_id(&cfg.source_id) {
            return Err(refuse::<()>("schedule", "invalid source_id")
                .unwrap_err()
                .into());
        }
        let offset = parse_timezone(&cfg.timezone)?;
        let spec = parse_spec(&cfg.spec)?;
        if let MissedPolicy::CatchUp { max } = cfg.missed {
            if max == 0 || max > MAX_CATCH_UP {
                return Err(refuse::<()>("schedule", "catch-up max must be 1 to 1000")
                    .unwrap_err()
                    .into());
            }
        }
        let cursor = Cursor::open(dir, &cfg.source_id, "schedule", now)?;
        Ok(ScheduleSource {
            cfg,
            offset,
            spec,
            cursor,
        })
    }

    pub fn cursor(&self) -> u64 {
        self.cursor.get()
    }

    pub fn cursor_mut(&mut self) -> &mut Cursor {
        &mut self.cursor
    }

    fn period_phase(&self) -> (i128, i128) {
        match self.spec {
            ScheduleSpec::Every { secs } => (secs as i128, 0),
            ScheduleSpec::DailyAt { hour, minute } => {
                (86_400, hour as i128 * 3600 + minute as i128 * 60)
            }
        }
    }

    /// Instants `t` with `cursor < t <= now`: `t = k * period + phase - offset` for integer `k`.
    fn due(&self, now: u64) -> Option<(i128, i128, i128, i128)> {
        let (period, phase) = self.period_phase();
        let off = self.offset as i128;
        let lo = self.cursor.get() as i128 + 1; // first candidate
        let hi = now as i128;
        let k_first = (lo + off - phase + period - 1).div_euclid(period);
        let k_last = (hi + off - phase).div_euclid(period);
        if k_last < k_first {
            None
        } else {
            Some((k_first, k_last, period, phase - off))
        }
    }

    /// One pass. Enqueues the instants the policy keeps, then advances the cursor past every due instant.
    /// If any enqueue fails, the cursor is not moved and the next run repeats the same keys, which the queue
    /// deduplicates. A cursor that cannot be written is an error after the enqueues, and a repeat is safe.
    pub fn run(&mut self, now: u64, api: &dyn EnqueueApi) -> Result<ScheduleRun, SourceError> {
        let mut out = ScheduleRun::default();
        let Some((k_first, k_last, period, shift)) = self.due(now) else {
            return Ok(out);
        };
        let total = (k_last - k_first + 1) as u128;
        let keep = match self.cfg.missed {
            MissedPolicy::Skip => 1u128,
            MissedPolicy::CatchUp { max } => max as u128,
        }
        .min(total);
        out.dropped = (total - keep) as u64;
        let start = k_last - keep as i128 + 1;
        for k in start..=k_last {
            let t = (k * period + shift) as u64;
            let key = format!("schedule:{}:{t}", self.cfg.source_id);
            let r = send(
                api,
                &self.cfg.agent_type,
                &self.cfg.job_type,
                "schedule",
                &self.cfg.source_id,
                key,
                json!({ "instant": t }),
            )?;
            out.fired.push(t);
            if !r.created {
                out.already_queued.push(t);
            }
        }
        let newest = (k_last * period + shift) as u64;
        self.cursor.advance(newest)?;
        Ok(out)
    }
}

// ---- webhook source --------------------------------------------------------------------------------

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// HMAC-SHA256 (RFC 2104). Built here: the `hmac` crate in the tree (0.12, in fastenv) is on `digest` 0.10
/// and cannot pair with the `sha2` 0.11 this crate uses. Checked against the RFC 4231 vectors in the tests.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(Sha256::digest(key).as_slice());
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(msg);
    let ih = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(ih);
    let mut o = [0u8; 32];
    o.copy_from_slice(outer.finalize().as_slice());
    o
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// The signature a sender must send: hex HMAC-SHA256 over `"<timestamp>.<delivery_id>."` and the body.
pub fn sign_webhook(secret: &[u8], timestamp: u64, delivery_id: &str, body: &[u8]) -> String {
    let mut m = format!("{timestamp}.{delivery_id}.").into_bytes();
    m.extend_from_slice(body);
    hex(&hmac_sha256(secret, &m))
}

#[derive(Clone)]
pub struct WebhookConfig {
    pub source_id: String,
    pub agent_type: String,
    pub job_type: String,
    /// Shared secret, at least 16 bytes. Never printed.
    pub secret: Vec<u8>,
    /// Authenticated deliveries accepted per `window_secs`.
    pub max_burst: u32,
    pub window_secs: u64,
    /// Deliveries stamped outside `now +/- tolerance_secs` are refused as stale or future.
    pub tolerance_secs: u64,
    pub max_body_bytes: usize,
}

impl std::fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("source_id", &self.source_id)
            .field("secret", &"<redacted>")
            .field("max_burst", &self.max_burst)
            .finish()
    }
}

pub struct WebhookRequest<'a> {
    pub delivery_id: &'a str,
    pub timestamp: u64,
    pub signature_hex: &'a str,
    pub body: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookError {
    /// Missing or wrong signature. Nothing was enqueued and no budget was used.
    Unauthenticated,
    /// Authentic but outside the timestamp tolerance: a replay of an old capture, or a skewed clock.
    OutsideTolerance,
    TooLarge,
    BadDelivery,
    /// More than `max_burst` authentic deliveries in the window. The sender retries with the same delivery
    /// id later, and the queue key still deduplicates.
    RateLimited,
    Enqueue(EnqueueError),
}

#[derive(Debug)]
pub struct WebhookSource {
    cfg: WebhookConfig,
    /// Acceptance times in the current window. In memory: a restart resets only this bound, not the dedupe.
    recent: VecDeque<u64>,
    defeat_authentication: bool,
}

impl WebhookSource {
    pub fn new(cfg: WebhookConfig) -> Result<WebhookSource, Refused> {
        if !valid_source_id(&cfg.source_id) {
            return refuse("webhook", "invalid source_id");
        }
        if cfg.secret.len() < 16 {
            return refuse(
                "webhook",
                "an unauthenticated or weak-secret webhook source is refused",
            );
        }
        if cfg.max_burst == 0 || cfg.window_secs == 0 || cfg.max_body_bytes == 0 {
            return refuse(
                "webhook",
                "max_burst, window_secs and max_body_bytes must be nonzero",
            );
        }
        Ok(WebhookSource {
            cfg,
            recent: VecDeque::new(),
            defeat_authentication: false,
        })
    }

    /// Defeat-run hook: skip the signature check. Used only by tests that show an unauthorized delivery
    /// starting work once the check is gone.
    #[doc(hidden)]
    pub fn defeat_authentication_for_test(&mut self) {
        self.defeat_authentication = true;
    }

    /// Order: size, delivery id, signature, timestamp, burst bound, enqueue. Only an authentic delivery
    /// reaches the burst bound, so an unauthenticated flood cannot starve the real sender.
    pub fn handle(
        &mut self,
        now: u64,
        req: &WebhookRequest<'_>,
        api: &dyn EnqueueApi,
    ) -> Result<EnqueueOutcome, WebhookError> {
        if req.body.len() > self.cfg.max_body_bytes {
            return Err(WebhookError::TooLarge);
        }
        if req.delivery_id.is_empty()
            || req.delivery_id.len() > 128
            || !req
                .delivery_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(WebhookError::BadDelivery);
        }
        let want = sign_webhook(&self.cfg.secret, req.timestamp, req.delivery_id, req.body);
        if !self.defeat_authentication && !ct_eq(want.as_bytes(), req.signature_hex.as_bytes()) {
            return Err(WebhookError::Unauthenticated);
        }
        if req.timestamp.abs_diff(now) > self.cfg.tolerance_secs {
            return Err(WebhookError::OutsideTolerance);
        }
        while self
            .recent
            .front()
            .is_some_and(|t| now.saturating_sub(*t) >= self.cfg.window_secs)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= self.cfg.max_burst as usize {
            return Err(WebhookError::RateLimited);
        }
        let key = format!("webhook:{}:{}", self.cfg.source_id, req.delivery_id);
        let body_sha = hex(Sha256::digest(req.body).as_slice());
        let r = send(
            api,
            &self.cfg.agent_type,
            &self.cfg.job_type,
            "webhook",
            &self.cfg.source_id,
            key,
            json!({ "delivery_id": req.delivery_id, "body_sha256": body_sha }),
        )
        .map_err(WebhookError::Enqueue)?;
        self.recent.push_back(now);
        Ok(r)
    }
}

// ---- database-event source -------------------------------------------------------------------------

/// One event of a durable, ordered feed. `payload_id` is an opaque id, never row data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbEvent {
    pub seq: u64,
    pub payload_id: String,
}

/// A durable ordered event log (for example a Postgres table read through the application API).
pub trait EventFeed {
    /// The authenticated identity of the peer behind this connection, such as a certificate fingerprint.
    fn peer_identity(&self) -> String;
    /// Up to `limit` events with `seq > after`, ascending. A dropped connection is `Disconnected`.
    fn poll(&mut self, after: u64, limit: usize) -> Result<Vec<DbEvent>, SourceError>;
}

#[derive(Debug, Clone)]
pub struct DatabaseEventConfig {
    pub source_id: String,
    pub agent_type: String,
    pub job_type: String,
    /// The only peer identity this source accepts.
    pub expected_identity: String,
    /// Events read and enqueued per `pump`. The burst bound.
    pub batch_limit: usize,
    /// Starting position for a source with no durable cursor, from `TriggerIntent::DatabaseEvent`.
    pub initial_cursor: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PumpRun {
    pub enqueued: Vec<u64>,
    pub already_queued: Vec<u64>,
    /// Events at or below the cursor that the feed replayed after a reconnect. Not enqueued again.
    pub replayed_ignored: u64,
}

#[derive(Debug)]
pub struct DatabaseEventSource {
    cfg: DatabaseEventConfig,
    cursor: Cursor,
    defeat_authentication: bool,
}

impl DatabaseEventSource {
    pub fn open(dir: &Path, cfg: DatabaseEventConfig) -> Result<DatabaseEventSource, SourceError> {
        if !valid_source_id(&cfg.source_id) {
            return Err(refuse::<()>("database_event", "invalid source_id")
                .unwrap_err()
                .into());
        }
        if cfg.expected_identity.is_empty() {
            return Err(
                refuse::<()>("database_event", "an unauthenticated feed is refused")
                    .unwrap_err()
                    .into(),
            );
        }
        if cfg.batch_limit == 0 || cfg.batch_limit > 10_000 {
            return Err(
                refuse::<()>("database_event", "batch_limit must be 1 to 10000")
                    .unwrap_err()
                    .into(),
            );
        }
        let cursor = Cursor::open(dir, &cfg.source_id, "database_event", cfg.initial_cursor)?;
        Ok(DatabaseEventSource {
            cfg,
            cursor,
            defeat_authentication: false,
        })
    }

    pub fn cursor(&self) -> u64 {
        self.cursor.get()
    }

    pub fn cursor_mut(&mut self) -> &mut Cursor {
        &mut self.cursor
    }

    /// Defeat-run hook: skip the peer identity check. Used only by tests.
    #[doc(hidden)]
    pub fn defeat_authentication_for_test(&mut self) {
        self.defeat_authentication = true;
    }

    /// Reads one bounded batch after the durable cursor and enqueues each event in order, advancing the
    /// cursor after each success. After a disconnect the caller reconnects and calls again: the feed may
    /// replay from before the cursor, and replayed events are ignored. A feed that returns events out of
    /// order is refused. A gap is not detected: the feed must be a gapless log.
    pub fn pump(
        &mut self,
        feed: &mut dyn EventFeed,
        api: &dyn EnqueueApi,
    ) -> Result<PumpRun, SourceError> {
        if !self.defeat_authentication && feed.peer_identity() != self.cfg.expected_identity {
            return Err(SourceError::Unauthenticated);
        }
        let after = self.cursor.get();
        let events = feed.poll(after, self.cfg.batch_limit)?;
        let mut run = PumpRun::default();
        let mut last = None;
        for e in events.into_iter().take(self.cfg.batch_limit) {
            if e.seq <= after {
                run.replayed_ignored += 1;
                continue;
            }
            if last.is_some_and(|l| e.seq <= l) {
                return Err(SourceError::Feed(format!("event {} out of order", e.seq)));
            }
            last = Some(e.seq);
            let key = format!("dbevent:{}:{}", self.cfg.source_id, e.seq);
            let r = send(
                api,
                &self.cfg.agent_type,
                &self.cfg.job_type,
                "database_event",
                &self.cfg.source_id,
                key,
                json!({ "event_seq": e.seq, "payload_id": e.payload_id }),
            )?;
            run.enqueued.push(e.seq);
            if !r.created {
                run.already_queued.push(e.seq);
            }
            self.cursor.advance(e.seq)?;
        }
        Ok(run)
    }
}
