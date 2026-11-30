//! Typed local policy and its evaluation (ADR 0004, runtime subset).
//!
//! Core accepts only the canonical binary policy built by [`Policy::encode`]
//! and re-validates it on [`Policy::decode`]. No YAML parser exists here.
//!
//! Semantics implemented, all fail closed:
//!
//! * Selectors decide which rules apply. Nothing the requester chooses in the
//!   request body is a selector. Every selector set of every rule must be
//!   non-empty, so a rule can never apply by omission.
//! * Any applicable `Deny` rule denies. With no applicable `Allow` rule the
//!   request is denied. A `Constrain` rule narrows but never grants.
//! * The effective constraint set is the intersection over every applicable
//!   `Allow` and `Constrain` rule: minimum of lifetimes, set intersection of
//!   scopes, destinations and delivery modes, maximum of assurance minima.
//!   A constrained field the request leaves unstated is a denial.
//! * Policies whose overlapping rules intersect to an empty set are rejected
//!   at decode time (pairwise check). Evaluation stays correct for any rule
//!   combination because it intersects every applicable rule.
//!
//! Not implemented: rate budgets, monitoring and audit-limit fields, quorum
//! updates, and the YAML compiler. A `Team` policy decodes, but
//! [`crate::runtime::Runtime::apply_policy`] refuses it until quorum exists.

use std::collections::{BTreeMap, BTreeSet};

use ciborium::Value;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::codec::{self, CodecError, Fields};

pub const POLICY_VERSION: u64 = 1;
pub const MAX_POLICY_BYTES: usize = 65_536;
pub const MAX_RULES: usize = 256;
pub const MAX_SET: usize = 64;
pub const MAX_STR: usize = 128;
pub const MAX_PATH_SEGMENTS: usize = 16;
/// Domain separator for signed policy bundles (ADR 0004, ADR 0006).
pub const POLICY_SIGN_DOMAIN: &[u8] = b"ccsd-policy-bundle-v1\0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyError {
    Codec(CodecError),
    Version,
    UnknownTag,
    EmptySelector,
    EmptyConstraintSet,
    DenyCarriesConstraints,
    DuplicateRule,
    BadRuleId,
    BadPattern,
    BadMember,
    TooManyRules,
    /// Two overlapping rules intersect to an empty set. Holds both rule IDs.
    Incompatible(String, String),
    /// Elements of a set or the rule list are not strictly ascending.
    NotSorted,
    /// The policy's Ed25519 signature is missing or invalid against the configured verifying key.
    InvalidSignature,
}

impl From<CodecError> for PolicyError {
    fn from(e: CodecError) -> Self {
        PolicyError::Codec(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    Authorize = 1,
    /// Release a stored static secret's plaintext to the consuming peer
    /// (ADR 0012). A separate selector, so no `Authorize` rule ever grants it.
    Release = 2,
    /// Start, advance or abort a manual rotation job of the secret (ADR 0007).
    /// A separate selector, so no `Authorize` or `Release` rule grants it.
    Rotate = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mode {
    Development = 1,
    Team = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeliveryMode {
    File = 1,
    CcsdProxy = 2,
    /// The plaintext goes over the core socket to the authorized peer that
    /// consumes it (ADR 0012). A weak path: the peer holds a copy. Under a
    /// `Team` policy an unbounded `delivery_modes` never grants it: an
    /// applicable `Allow` rule must name it (see [`names_socket_release`]).
    SocketRelease = 3,
    /// CCSD sets the plaintext as an environment variable in the authorized
    /// workload's container at activation, through fastenv's barrier release.
    /// Owner decision, 6 November 2026: a lower-security opt-in. Unlike every
    /// other mode, an unbounded `delivery_modes` never admits it: the
    /// effective constraints must name it (see [`names_environment`]).
    Environment = 4,
    /// Core sends the authorized peer a SCRAM-SHA-256 verifier of a Postgres
    /// broker's role password, never the password, so `initdb` stores it as
    /// the role's password (ADR 0013, "The server's own bootstrap"). Like
    /// `Environment`, an unbounded `delivery_modes` never admits it: the
    /// effective constraints must name it (see [`names_scram_verifier`]).
    ScramVerifier = 5,
    /// Core sends the authorized peer an Argon2id PHC string derived from a
    /// stored password, never the password, so an app stores it as its first
    /// administrator's credential (ADR 0012, "The administrator's hash
    /// release"). Like `ScramVerifier`, an unbounded `delivery_modes` never
    /// admits it: the effective constraints must name it (see
    /// [`names_argon2id_hash`]).
    Argon2idHash = 6,
}

/// Whether effective constraints name the environment delivery mode
/// explicitly. A rule that leaves `delivery_modes` unbounded does not opt in:
/// the lower-security environment delivery is refused unless policy names it.
pub fn names_environment(c: &Constraints) -> bool {
    c.delivery_modes
        .as_ref()
        .is_some_and(|m| m.contains(&DeliveryMode::Environment))
}

/// Whether an `Allow` rule applying to `req` names the socket release delivery
/// mode in its own `delivery_modes`. A `Team` policy grants a socket release
/// only then. An unbounded `Allow` rule does not name it, and a `Constrain`
/// rule that does grants nothing (ADR 0004). [`Policy::evaluate`] decides
/// separately whether the effective constraints admit the mode.
pub fn names_socket_release(policy: &Policy, req: &Request) -> bool {
    let Some(path) = path_segments(&req.path) else {
        return false;
    };
    policy.rules.iter().any(|r| {
        r.kind == RuleKind::Allow
            && r.selectors.applies(req, &path)
            && r.constraints
                .delivery_modes
                .as_ref()
                .is_some_and(|m| m.contains(&DeliveryMode::SocketRelease))
    })
}

/// Whether effective constraints name the SCRAM verifier delivery mode
/// explicitly. A rule that leaves `delivery_modes` unbounded, or that names
/// only other modes, does not grant a verifier release.
pub fn names_scram_verifier(c: &Constraints) -> bool {
    c.delivery_modes
        .as_ref()
        .is_some_and(|m| m.contains(&DeliveryMode::ScramVerifier))
}

/// Whether effective constraints name the Argon2id hash delivery mode
/// explicitly. A rule that leaves `delivery_modes` unbounded, or that names
/// only other modes, does not grant a hash release.
pub fn names_argon2id_hash(c: &Constraints) -> bool {
    c.delivery_modes
        .as_ref()
        .is_some_and(|m| m.contains(&DeliveryMode::Argon2idHash))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleKind {
    Allow = 1,
    /// Narrows an existing grant. Grants nothing on its own.
    Constrain = 2,
    Deny = 3,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Selectors {
    pub actions: BTreeSet<Action>,
    pub uids: BTreeSet<u32>,
    /// Path patterns: literal segments, whole-segment `*`, terminal `**`.
    pub paths: BTreeSet<String>,
    pub tiers: BTreeSet<u8>,
}

/// `None` means the rule imposes no bound on that field.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Constraints {
    pub max_local_lifetime_secs: Option<u64>,
    pub max_upstream_lifetime_secs: Option<u64>,
    pub scopes: Option<BTreeSet<String>>,
    pub destinations: Option<BTreeSet<String>>,
    pub delivery_modes: Option<BTreeSet<DeliveryMode>>,
    pub min_assurance: Option<u8>,
    /// A `Rotate` rule's overlap cap in seconds (ADR 0007). Smaller than the
    /// operator's maximum wins. It bounds a rotation start's cap only.
    pub max_rotation_overlap_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub id: String,
    pub kind: RuleKind,
    pub selectors: Selectors,
    pub constraints: Constraints,
}

/// Whether a policy-registered monitoring source is mandatory or optional (ADR 0006).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SourceMode {
    /// Proxy requests and stream reauthorizations require a fresh healthy report within `SOURCE_HEALTH_MAX_AGE_SECS`.
    Mandatory = 1,
    /// Health reports are accepted and tracked; stale or unhealthy status is reported as degraded without pausing proxy streams.
    Optional = 2,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub store_id: [u8; 16],
    pub policy_epoch: u64,
    pub roster_epoch: u64,
    pub mode: Mode,
    pub rules: Vec<Rule>,
    /// Monitoring sources registered by signed policy (`source_name -> SourceMode`, ADR 0006).
    pub sources: BTreeMap<String, SourceMode>,
}

/// Why a request was denied. Stable names for audit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    MalformedRequest,
    ExplicitDeny,
    NoApplicableAllow,
    LocalLifetime,
    UpstreamLifetime,
    Scope,
    Destination,
    DeliveryMode,
    Assurance,
    MissingValue,
}

/// A request to authorize. Only `action`, `uid`, `path` and `tier` select rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub action: Action,
    pub uid: u32,
    pub path: String,
    pub tier: u8,
    pub assurance: u8,
    pub local_lifetime_secs: u64,
    pub upstream_lifetime_secs: Option<u64>,
    pub scopes: BTreeSet<String>,
    pub destination: Option<String>,
    pub delivery_mode: DeliveryMode,
}

// ---- paths ----------------------------------------------------------------

fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_STR
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Splits a logical path. Root `/` is not a secret name and is refused.
fn path_segments(path: &str) -> Option<Vec<&str>> {
    let rest = path.strip_prefix('/')?;
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.len() > MAX_PATH_SEGMENTS || !segs.iter().all(|s| valid_segment(s)) {
        return None;
    }
    Some(segs)
}

/// Whether `path` is a valid logical secret path (not a pattern).
pub(crate) fn is_valid_path(path: &str) -> bool {
    path_segments(path).is_some()
}

fn pattern_segments(pattern: &str) -> Option<Vec<&str>> {
    let rest = pattern.strip_prefix('/')?;
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.len() > MAX_PATH_SEGMENTS {
        return None;
    }
    for (i, s) in segs.iter().enumerate() {
        let last = i + 1 == segs.len();
        let ok = valid_segment(s) || *s == "*" || (*s == "**" && last);
        if !ok {
            return None;
        }
    }
    Some(segs)
}

fn matches(pattern: &[&str], path: &[&str]) -> bool {
    match (pattern.first(), path.first()) {
        (Some(&"**"), _) => true,
        (None, None) => true,
        (Some(&p), Some(&s)) if p == "*" || p == s => matches(&pattern[1..], &path[1..]),
        _ => false,
    }
}

fn overlap(a: &[&str], b: &[&str]) -> bool {
    match (a.first(), b.first()) {
        (Some(&"**"), _) | (_, Some(&"**")) => true,
        (None, None) => true,
        (Some(&x), Some(&y)) if x == "*" || y == "*" || x == y => overlap(&a[1..], &b[1..]),
        _ => false,
    }
}

// ---- constraint algebra ---------------------------------------------------

fn min_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) | (None, x) => x,
    }
}

fn max_opt(a: Option<u8>, b: Option<u8>) -> Option<u8> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, None) | (None, x) => x,
    }
}

fn inter<T: Ord + Clone>(a: &Option<BTreeSet<T>>, b: &Option<BTreeSet<T>>) -> Option<BTreeSet<T>> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.intersection(y).cloned().collect()),
        (Some(x), None) | (None, Some(x)) => Some(x.clone()),
        (None, None) => None,
    }
}

impl Constraints {
    fn intersect(&self, other: &Constraints) -> Constraints {
        Constraints {
            max_local_lifetime_secs: min_opt(
                self.max_local_lifetime_secs,
                other.max_local_lifetime_secs,
            ),
            max_upstream_lifetime_secs: min_opt(
                self.max_upstream_lifetime_secs,
                other.max_upstream_lifetime_secs,
            ),
            scopes: inter(&self.scopes, &other.scopes),
            destinations: inter(&self.destinations, &other.destinations),
            delivery_modes: inter(&self.delivery_modes, &other.delivery_modes),
            min_assurance: max_opt(self.min_assurance, other.min_assurance),
            max_rotation_overlap_secs: min_opt(
                self.max_rotation_overlap_secs,
                other.max_rotation_overlap_secs,
            ),
        }
    }

    fn has_empty_set(&self) -> bool {
        self.scopes.as_ref().is_some_and(|s| s.is_empty())
            || self.destinations.as_ref().is_some_and(|s| s.is_empty())
            || self.delivery_modes.as_ref().is_some_and(|s| s.is_empty())
    }

    fn is_unconstrained(&self) -> bool {
        *self == Constraints::default()
    }
}

impl Selectors {
    fn any_empty(&self) -> bool {
        self.actions.is_empty()
            || self.uids.is_empty()
            || self.paths.is_empty()
            || self.tiers.is_empty()
    }

    fn applies(&self, req: &Request, path: &[&str]) -> bool {
        self.actions.contains(&req.action)
            && self.uids.contains(&req.uid)
            && self.tiers.contains(&req.tier)
            && self
                .paths
                .iter()
                .any(|p| pattern_segments(p).is_some_and(|p| matches(&p, path)))
    }

    fn overlaps(&self, other: &Selectors) -> bool {
        self.actions.intersection(&other.actions).next().is_some()
            && self.uids.intersection(&other.uids).next().is_some()
            && self.tiers.intersection(&other.tiers).next().is_some()
            && self.paths.iter().any(|a| {
                other
                    .paths
                    .iter()
                    .any(|b| match (pattern_segments(a), pattern_segments(b)) {
                        (Some(a), Some(b)) => overlap(&a, &b),
                        _ => false,
                    })
            })
    }
}

// ---- validation -----------------------------------------------------------

fn valid_rule_id(id: &str) -> bool {
    valid_segment(id)
}

fn valid_member(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_STR
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/'))
}

impl Policy {
    /// Structural and semantic validation. [`Policy::decode`] always runs it.
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.rules.len() > MAX_RULES {
            return Err(PolicyError::TooManyRules);
        }
        let mut seen = BTreeSet::new();
        for rule in &self.rules {
            if !valid_rule_id(&rule.id) {
                return Err(PolicyError::BadRuleId);
            }
            if !seen.insert(rule.id.as_str()) {
                return Err(PolicyError::DuplicateRule);
            }
            if rule.selectors.any_empty() {
                return Err(PolicyError::EmptySelector);
            }
            if rule
                .selectors
                .paths
                .iter()
                .any(|p| pattern_segments(p).is_none())
            {
                return Err(PolicyError::BadPattern);
            }
            if rule.kind == RuleKind::Deny && !rule.constraints.is_unconstrained() {
                return Err(PolicyError::DenyCarriesConstraints);
            }
            if rule.constraints.has_empty_set() {
                return Err(PolicyError::EmptyConstraintSet);
            }
            let members = rule
                .constraints
                .scopes
                .iter()
                .chain(rule.constraints.destinations.iter())
                .flatten();
            if members.into_iter().any(|m| !valid_member(m)) {
                return Err(PolicyError::BadMember);
            }
        }
        let grantish: Vec<&Rule> = self
            .rules
            .iter()
            .filter(|r| r.kind != RuleKind::Deny)
            .collect();
        for (i, a) in grantish.iter().enumerate() {
            for b in &grantish[i + 1..] {
                if a.selectors.overlaps(&b.selectors)
                    && a.constraints.intersect(&b.constraints).has_empty_set()
                {
                    return Err(PolicyError::Incompatible(a.id.clone(), b.id.clone()));
                }
            }
        }
        if self.sources.len() > MAX_SET || self.sources.keys().any(|name| !valid_member(name)) {
            return Err(PolicyError::BadMember);
        }
        Ok(())
    }

    /// Signs the canonical bytes of this policy with `signing_key` over [`POLICY_SIGN_DOMAIN`].
    pub fn sign(&self, signing_key: &SigningKey) -> [u8; 64] {
        let mut msg = Vec::with_capacity(POLICY_SIGN_DOMAIN.len() + 256);
        msg.extend_from_slice(POLICY_SIGN_DOMAIN);
        msg.extend_from_slice(&self.encode());
        let sig: Signature = signing_key.sign(&msg);
        let mut out = [0u8; 64];
        out.copy_from_slice(&sig.normalize_s().to_bytes());
        out
    }

    /// Verifies a signature over [`POLICY_SIGN_DOMAIN`] || `bytes` and decodes the policy.
    pub fn verify_signature(
        bytes: &[u8],
        signature: &[u8; 64],
        verifying_key_sec1: &[u8],
    ) -> Result<Policy, PolicyError> {
        let vk = VerifyingKey::from_sec1_bytes(verifying_key_sec1)
            .map_err(|_| PolicyError::InvalidSignature)?;
        let sig = Signature::from_slice(signature.as_slice())
            .map_err(|_| PolicyError::InvalidSignature)?;
        let mut msg = Vec::with_capacity(POLICY_SIGN_DOMAIN.len() + bytes.len());
        msg.extend_from_slice(POLICY_SIGN_DOMAIN);
        msg.extend_from_slice(bytes);
        vk.verify(&msg, &sig)
            .map_err(|_| PolicyError::InvalidSignature)?;
        Self::decode(bytes)
    }

    /// The canonical bytes. Rules are ordered by ID so input order is irrelevant.
    pub fn encode(&self) -> Vec<u8> {
        let mut rules: Vec<&Rule> = self.rules.iter().collect();
        rules.sort_by(|a, b| a.id.cmp(&b.id));
        let mut items = vec![
            codec::uint(POLICY_VERSION),
            codec::bytes(&self.store_id),
            codec::uint(self.policy_epoch),
            codec::uint(self.roster_epoch),
            codec::uint(self.mode as u64),
            codec::array(rules.into_iter().map(encode_rule).collect()),
        ];
        if !self.sources.is_empty() {
            items.push(codec::array(
                self.sources
                    .iter()
                    .map(|(name, mode)| {
                        codec::array(vec![codec::text(name), codec::uint(*mode as u64)])
                    })
                    .collect(),
            ));
        }
        codec::encode(&codec::array(items))
    }

    /// SHA-256 of the canonical bytes. Approval binds this, not any rendering.
    pub fn hash(&self) -> [u8; 32] {
        Sha256::digest(self.encode()).into()
    }

    pub fn decode(bytes: &[u8]) -> Result<Policy, PolicyError> {
        let value = codec::decode_canonical(bytes, MAX_POLICY_BYTES)?;
        let mut f = Fields::new(&value)?;
        if f.u64()? != POLICY_VERSION {
            return Err(PolicyError::Version);
        }
        let store_id = f.fixed::<16>()?;
        let policy_epoch = f.u64()?;
        let roster_epoch = f.u64()?;
        let mode = match f.u8()? {
            1 => Mode::Development,
            2 => Mode::Team,
            _ => return Err(PolicyError::UnknownTag),
        };
        let mut rules_f = f.array(MAX_RULES)?;
        let mut sources = BTreeMap::new();
        if f.remaining() > 0 {
            let mut sources_f = f.array(MAX_SET)?;
            if sources_f.remaining() == 0 {
                return Err(PolicyError::Codec(CodecError::NonCanonical));
            }
            let mut prev_name: Option<String> = None;
            while sources_f.remaining() > 0 {
                let mut s = sources_f.array(2)?;
                let name = s.text(MAX_STR)?.to_string();
                let src_mode = match s.u8()? {
                    1 => SourceMode::Mandatory,
                    2 => SourceMode::Optional,
                    _ => return Err(PolicyError::UnknownTag),
                };
                s.finish()?;
                if let Some(prev) = &prev_name {
                    if prev >= &name {
                        return Err(PolicyError::NotSorted);
                    }
                }
                prev_name = Some(name.clone());
                sources.insert(name, src_mode);
            }
        }
        f.finish()?;
        let mut rules = Vec::new();
        while rules_f.remaining() > 0 {
            let mut r = rules_f.array(4)?;
            let id = r.text(MAX_STR)?.to_string();
            let kind = match r.u8()? {
                1 => RuleKind::Allow,
                2 => RuleKind::Constrain,
                3 => RuleKind::Deny,
                _ => return Err(PolicyError::UnknownTag),
            };
            let selectors = decode_selectors(&mut r)?;
            let constraints = decode_constraints(&mut r)?;
            r.finish()?;
            rules.push(Rule {
                id,
                kind,
                selectors,
                constraints,
            });
        }
        if rules.windows(2).any(|w| w[0].id >= w[1].id) {
            return Err(PolicyError::NotSorted);
        }
        let policy = Policy {
            store_id,
            policy_epoch,
            roster_epoch,
            mode,
            rules,
            sources,
        };
        policy.validate()?;
        Ok(policy)
    }

    /// The smallest overlap cap any rule that applies to the `Rotate` request
    /// `req` sets, or `None` when no rule sets one.
    pub fn rotation_overlap_cap(&self, req: &Request) -> Option<u64> {
        let path = path_segments(&req.path)?;
        self.rules
            .iter()
            .filter(|r| r.kind != RuleKind::Deny && r.selectors.applies(req, &path))
            .filter_map(|r| r.constraints.max_rotation_overlap_secs)
            .min()
    }

    /// Evaluates `req`. `Ok` holds the effective constraints that were met.
    pub fn evaluate(&self, req: &Request) -> Result<Constraints, Denial> {
        let Some(path) = path_segments(&req.path) else {
            return Err(Denial::MalformedRequest);
        };
        if req.local_lifetime_secs == 0 {
            return Err(Denial::MalformedRequest);
        }
        let applicable: Vec<&Rule> = self
            .rules
            .iter()
            .filter(|r| r.selectors.applies(req, &path))
            .collect();
        if applicable.iter().any(|r| r.kind == RuleKind::Deny) {
            return Err(Denial::ExplicitDeny);
        }
        if !applicable.iter().any(|r| r.kind == RuleKind::Allow) {
            return Err(Denial::NoApplicableAllow);
        }
        let eff = applicable.iter().fold(Constraints::default(), |acc, r| {
            acc.intersect(&r.constraints)
        });
        if eff
            .max_local_lifetime_secs
            .is_some_and(|m| req.local_lifetime_secs > m)
        {
            return Err(Denial::LocalLifetime);
        }
        if let Some(max) = eff.max_upstream_lifetime_secs {
            match req.upstream_lifetime_secs {
                None => return Err(Denial::MissingValue),
                Some(v) if v > max => return Err(Denial::UpstreamLifetime),
                Some(_) => {}
            }
        }
        if eff
            .scopes
            .as_ref()
            .is_some_and(|s| !req.scopes.is_subset(s))
        {
            return Err(Denial::Scope);
        }
        if let Some(allowed) = &eff.destinations {
            match &req.destination {
                None => return Err(Denial::MissingValue),
                Some(d) if !allowed.contains(d) => return Err(Denial::Destination),
                Some(_) => {}
            }
        }
        if eff
            .delivery_modes
            .as_ref()
            .is_some_and(|m| !m.contains(&req.delivery_mode))
        {
            return Err(Denial::DeliveryMode);
        }
        if eff.min_assurance.is_some_and(|m| req.assurance < m) {
            return Err(Denial::Assurance);
        }
        Ok(eff)
    }
}

// ---- encoding -------------------------------------------------------------

fn enc_set<T>(items: impl Iterator<Item = T>, f: impl Fn(T) -> Value) -> Value {
    codec::array(items.map(f).collect())
}

fn enc_opt_set<T>(set: &Option<BTreeSet<T>>, f: impl Fn(&T) -> Value) -> Value {
    match set {
        None => Value::Null,
        Some(s) => codec::array(s.iter().map(f).collect()),
    }
}

fn enc_opt_u64(v: Option<u64>) -> Value {
    v.map_or(Value::Null, codec::uint)
}

fn encode_rule(rule: &Rule) -> Value {
    let s = &rule.selectors;
    let c = &rule.constraints;
    codec::array(vec![
        codec::text(&rule.id),
        codec::uint(rule.kind as u64),
        codec::array(vec![
            enc_set(s.actions.iter(), |a| codec::uint(*a as u64)),
            enc_set(s.uids.iter(), |u| codec::uint(u64::from(*u))),
            enc_set(s.paths.iter(), |p| codec::text(p)),
            enc_set(s.tiers.iter(), |t| codec::uint(u64::from(*t))),
        ]),
        codec::array(
            vec![
                enc_opt_u64(c.max_local_lifetime_secs),
                enc_opt_u64(c.max_upstream_lifetime_secs),
                enc_opt_set(&c.scopes, |x| codec::text(x)),
                enc_opt_set(&c.destinations, |x| codec::text(x)),
                enc_opt_set(&c.delivery_modes, |m| codec::uint(*m as u64)),
                enc_opt_u64(c.min_assurance.map(u64::from)),
            ]
            .into_iter()
            // Appended only when set, so a policy without the field keeps its
            // canonical bytes and hash.
            .chain(c.max_rotation_overlap_secs.map(codec::uint))
            .collect(),
        ),
    ])
}

fn dec_set<'a, T: Ord>(
    f: &mut Fields<'a>,
    read: impl Fn(&'a Value) -> Result<T, PolicyError>,
) -> Result<BTreeSet<T>, PolicyError> {
    let arr = f.array(MAX_SET)?;
    dec_set_items(arr, read)
}

fn dec_set_items<'a, T: Ord>(
    arr: Fields<'a>,
    read: impl Fn(&'a Value) -> Result<T, PolicyError>,
) -> Result<BTreeSet<T>, PolicyError> {
    // Fields has no public element iterator over Values, so re-walk through a
    // helper that exposes them in order.
    let items = arr.into_values();
    let mut out = Vec::new();
    for v in items {
        out.push(read(v)?);
    }
    if out.windows(2).any(|w| w[0] >= w[1]) {
        return Err(PolicyError::NotSorted);
    }
    Ok(out.into_iter().collect())
}

fn decode_selectors(r: &mut Fields<'_>) -> Result<Selectors, PolicyError> {
    let mut s = r.array(4)?;
    let actions = dec_set(&mut s, |v| match codec::value_u64(v)? {
        1 => Ok(Action::Authorize),
        2 => Ok(Action::Release),
        3 => Ok(Action::Rotate),
        _ => Err(PolicyError::UnknownTag),
    })?;
    let uids = dec_set(&mut s, |v| {
        u32::try_from(codec::value_u64(v)?).map_err(|_| PolicyError::Codec(CodecError::Shape))
    })?;
    let paths = dec_set(&mut s, |v| Ok(codec::value_text(v, MAX_STR)?.to_string()))?;
    let tiers = dec_set(&mut s, |v| {
        u8::try_from(codec::value_u64(v)?).map_err(|_| PolicyError::Codec(CodecError::Shape))
    })?;
    s.finish()?;
    Ok(Selectors {
        actions,
        uids,
        paths,
        tiers,
    })
}

fn dec_opt_set<'a, T: Ord>(
    f: &mut Fields<'a>,
    read: impl Fn(&'a Value) -> Result<T, PolicyError>,
) -> Result<Option<BTreeSet<T>>, PolicyError> {
    let arr = f.optional(|v| match v {
        Value::Array(items) if items.len() <= MAX_SET => Ok(Fields::new(v)?),
        _ => Err(CodecError::Shape),
    })?;
    arr.map(|a| dec_set_items(a, read)).transpose()
}

fn decode_constraints(r: &mut Fields<'_>) -> Result<Constraints, PolicyError> {
    let mut c = r.array(7)?;
    let max_local_lifetime_secs = c.optional(codec::value_u64)?;
    let max_upstream_lifetime_secs = c.optional(codec::value_u64)?;
    let scopes = dec_opt_set(&mut c, |v| Ok(codec::value_text(v, MAX_STR)?.to_string()))?;
    let destinations = dec_opt_set(&mut c, |v| Ok(codec::value_text(v, MAX_STR)?.to_string()))?;
    let delivery_modes = dec_opt_set(&mut c, |v| match codec::value_u64(v)? {
        1 => Ok(DeliveryMode::File),
        2 => Ok(DeliveryMode::CcsdProxy),
        3 => Ok(DeliveryMode::SocketRelease),
        4 => Ok(DeliveryMode::Environment),
        5 => Ok(DeliveryMode::ScramVerifier),
        6 => Ok(DeliveryMode::Argon2idHash),
        _ => Err(PolicyError::UnknownTag),
    })?;
    let min_assurance =
        c.optional(|v| u8::try_from(codec::value_u64(v)?).map_err(|_| CodecError::Shape))?;
    let max_rotation_overlap_secs = if c.remaining() > 0 {
        Some(c.optional(codec::value_u64)?.ok_or(CodecError::Shape)?)
    } else {
        None
    };
    c.finish()?;
    Ok(Constraints {
        max_local_lifetime_secs,
        max_upstream_lifetime_secs,
        scopes,
        destinations,
        delivery_modes,
        min_assurance,
        max_rotation_overlap_secs,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn set<T: Ord>(items: impl IntoIterator<Item = T>) -> BTreeSet<T> {
        items.into_iter().collect()
    }

    pub(crate) fn rule(id: &str, kind: RuleKind, path: &str, c: Constraints) -> Rule {
        Rule {
            id: id.into(),
            kind,
            selectors: Selectors {
                actions: set([Action::Authorize]),
                uids: set([1000]),
                paths: set([path.to_string()]),
                tiers: set([1]),
            },
            constraints: c,
        }
    }

    pub(crate) fn policy(rules: Vec<Rule>) -> Policy {
        Policy {
            store_id: [9; 16],
            policy_epoch: 1,
            roster_epoch: 1,
            mode: Mode::Development,
            rules,
            sources: BTreeMap::new(),
        }
    }

    pub(crate) fn request() -> Request {
        Request {
            action: Action::Authorize,
            uid: 1000,
            path: "/app/key".into(),
            tier: 1,
            assurance: 1,
            local_lifetime_secs: 30,
            upstream_lifetime_secs: Some(300),
            scopes: set(["read".to_string()]),
            destination: Some("api.example".into()),
            delivery_mode: DeliveryMode::CcsdProxy,
        }
    }

    fn lifetime(secs: u64) -> Constraints {
        Constraints {
            max_upstream_lifetime_secs: Some(secs),
            ..Default::default()
        }
    }

    #[test]
    fn roundtrip_is_canonical_and_order_independent() {
        let a = rule("a", RuleKind::Allow, "/app/**", lifetime(300));
        let d = rule("d", RuleKind::Deny, "/app/secret", Constraints::default());
        let p1 = policy(vec![a.clone(), d.clone()]);
        let p2 = policy(vec![d, a]);
        assert_eq!(p1.encode(), p2.encode());
        assert_eq!(p1.hash(), p2.hash());
        let back = Policy::decode(&p1.encode()).unwrap();
        assert_eq!(back.encode(), p1.encode());
    }

    #[test]
    fn non_canonical_and_malformed_bytes_are_refused() {
        let p = policy(vec![rule("a", RuleKind::Allow, "/app/**", lifetime(300))]);
        let good = p.encode();
        let mut trailing = good.clone();
        trailing.push(0);
        assert_eq!(
            Policy::decode(&trailing),
            Err(PolicyError::Codec(CodecError::NonCanonical))
        );
        assert!(Policy::decode(&[]).is_err());
        assert!(Policy::decode(&good[..good.len() - 1]).is_err());
        let huge = vec![0u8; MAX_POLICY_BYTES + 1];
        assert_eq!(
            Policy::decode(&huge),
            Err(PolicyError::Codec(CodecError::TooLarge))
        );
        // Indefinite-length array header (0x9f ... 0xff) wrapping the same items.
        let mut indef = vec![0x9f];
        indef.extend_from_slice(&good[1..]);
        indef.push(0xff);
        assert!(Policy::decode(&indef).is_err());
    }

    #[test]
    fn mutated_policies_never_panic_and_accepted_ones_reencode_identically() {
        let p = policy(vec![
            rule("a", RuleKind::Allow, "/app/**", lifetime(300)),
            rule("b", RuleKind::Constrain, "/app/*", lifetime(100)),
        ]);
        let good = p.encode();
        for i in 0..good.len() {
            for flip in [0x01u8, 0x80, 0xff] {
                let mut m = good.clone();
                m[i] ^= flip;
                if let Ok(q) = Policy::decode(&m) {
                    assert_eq!(q.encode(), m);
                }
            }
        }
    }

    #[test]
    fn unsorted_rules_and_sets_are_refused() {
        use crate::codec as c;
        let p = policy(vec![
            rule("a", RuleKind::Allow, "/a/**", Constraints::default()),
            rule("b", RuleKind::Allow, "/b/**", Constraints::default()),
        ]);
        let value = c::decode_canonical(&p.encode(), MAX_POLICY_BYTES).unwrap();
        let Value::Array(mut top) = value else {
            panic!()
        };
        let Value::Array(rules) = &mut top[5] else {
            panic!()
        };
        rules.reverse();
        let swapped = c::encode(&Value::Array(top));
        assert_eq!(Policy::decode(&swapped), Err(PolicyError::NotSorted));
    }

    #[test]
    fn structural_rules() {
        let mut empty = rule("a", RuleKind::Allow, "/a", Constraints::default());
        empty.selectors.uids.clear();
        assert_eq!(
            policy(vec![empty]).validate(),
            Err(PolicyError::EmptySelector)
        );
        let dup = vec![
            rule("a", RuleKind::Allow, "/a", Constraints::default()),
            rule("a", RuleKind::Deny, "/b", Constraints::default()),
        ];
        assert_eq!(policy(dup).validate(), Err(PolicyError::DuplicateRule));
        let deny_c = rule("a", RuleKind::Deny, "/a", lifetime(5));
        assert_eq!(
            policy(vec![deny_c]).validate(),
            Err(PolicyError::DenyCarriesConstraints)
        );
        let empty_set = Constraints {
            scopes: Some(BTreeSet::new()),
            ..Default::default()
        };
        let r = rule("a", RuleKind::Allow, "/a", empty_set);
        assert_eq!(
            policy(vec![r]).validate(),
            Err(PolicyError::EmptyConstraintSet)
        );
        for bad in [
            "a", "/", "/a//b", "/a/../b", "/a/b*", "/a/**/b", "/a/%2e", "/a b",
        ] {
            let r = rule("a", RuleKind::Allow, bad, Constraints::default());
            assert_eq!(
                policy(vec![r]).validate(),
                Err(PolicyError::BadPattern),
                "{bad}"
            );
        }
        let too_many: Vec<Rule> = (0..=MAX_RULES)
            .map(|i| {
                rule(
                    &format!("r{i}"),
                    RuleKind::Deny,
                    "/zz",
                    Constraints::default(),
                )
            })
            .collect();
        assert_eq!(policy(too_many).validate(), Err(PolicyError::TooManyRules));
    }

    #[test]
    fn path_matching_vectors() {
        let m = |pat: &str, path: &str| {
            matches(
                &pattern_segments(pat).unwrap(),
                &path_segments(path).unwrap(),
            )
        };
        assert!(m("/team/*", "/team/a"));
        assert!(!m("/team/*", "/team"));
        assert!(!m("/team/*", "/team/a/b"));
        assert!(m("/team/**", "/team"));
        assert!(m("/team/**", "/team/a/b/c"));
        assert!(!m("/team/**", "/teams"));
        assert!(!m("/team/a", "/team/A"));
        assert!(path_segments("/").is_none());
        assert!(path_segments("/a/./b").is_none());
        assert!(path_segments("a/b").is_none());
    }

    #[test]
    fn selectors_alone_choose_rules() {
        let p = policy(vec![rule(
            "a",
            RuleKind::Allow,
            "/app/**",
            Constraints::default(),
        )]);
        assert!(p.evaluate(&request()).is_ok());
        let mut r = request();
        r.uid = 1001;
        assert_eq!(p.evaluate(&r), Err(Denial::NoApplicableAllow));
        let mut r = request();
        r.tier = 2;
        assert_eq!(p.evaluate(&r), Err(Denial::NoApplicableAllow));
        let mut r = request();
        r.path = "/other/key".into();
        assert_eq!(p.evaluate(&r), Err(Denial::NoApplicableAllow));
        let mut r = request();
        r.path = "/app/../x".into();
        assert_eq!(p.evaluate(&r), Err(Denial::MalformedRequest));
        let mut r = request();
        r.local_lifetime_secs = 0;
        assert_eq!(p.evaluate(&r), Err(Denial::MalformedRequest));
        assert_eq!(
            policy(vec![]).evaluate(&request()),
            Err(Denial::NoApplicableAllow)
        );
    }

    #[test]
    fn deny_beats_allow_and_constrain_alone_grants_nothing() {
        let p = policy(vec![
            rule("a", RuleKind::Allow, "/app/**", Constraints::default()),
            rule("d", RuleKind::Deny, "/app/key", Constraints::default()),
        ]);
        assert_eq!(p.evaluate(&request()), Err(Denial::ExplicitDeny));
        let only_constrain = policy(vec![rule(
            "c",
            RuleKind::Constrain,
            "/app/**",
            lifetime(300),
        )]);
        assert_eq!(
            only_constrain.evaluate(&request()),
            Err(Denial::NoApplicableAllow)
        );
    }

    /// AR-01 golden counterexamples from ADR 0004, in both rule orders.
    #[test]
    fn overlapping_allows_intersect_in_both_orders() {
        type Case = (Constraints, Constraints, Box<dyn Fn(&mut Request)>, Denial);
        let cases: Vec<Case> = vec![
            (
                lifetime(3600),
                lifetime(300),
                Box::new(|r| r.upstream_lifetime_secs = Some(3600)),
                Denial::UpstreamLifetime,
            ),
            (
                Constraints {
                    scopes: Some(set(["read".to_string(), "write".to_string()])),
                    ..Default::default()
                },
                Constraints {
                    scopes: Some(set(["read".to_string(), "admin".to_string()])),
                    ..Default::default()
                },
                Box::new(|r| r.scopes = set(["write".to_string()])),
                Denial::Scope,
            ),
            (
                Constraints {
                    delivery_modes: Some(set([DeliveryMode::File, DeliveryMode::CcsdProxy])),
                    ..Default::default()
                },
                Constraints {
                    delivery_modes: Some(set([DeliveryMode::CcsdProxy])),
                    ..Default::default()
                },
                Box::new(|r| r.delivery_mode = DeliveryMode::File),
                Denial::DeliveryMode,
            ),
            (
                Constraints {
                    destinations: Some(set(["a".to_string(), "b".to_string()])),
                    ..Default::default()
                },
                Constraints {
                    destinations: Some(set(["b".to_string()])),
                    ..Default::default()
                },
                Box::new(|r| r.destination = Some("a".into())),
                Denial::Destination,
            ),
            (
                Constraints {
                    min_assurance: Some(1),
                    ..Default::default()
                },
                Constraints {
                    min_assurance: Some(3),
                    ..Default::default()
                },
                Box::new(|r| r.assurance = 2),
                Denial::Assurance,
            ),
            (
                Constraints {
                    max_local_lifetime_secs: Some(60),
                    ..Default::default()
                },
                Constraints {
                    max_local_lifetime_secs: Some(10),
                    ..Default::default()
                },
                Box::new(|r| r.local_lifetime_secs = 30),
                Denial::LocalLifetime,
            ),
        ];
        for (wide, narrow, bad, expect) in cases {
            for order in 0..2 {
                let a = rule("a", RuleKind::Allow, "/app/**", wide.clone());
                let b = rule("b", RuleKind::Allow, "/app/key", narrow.clone());
                let rules = if order == 0 { vec![a, b] } else { vec![b, a] };
                let p = policy(rules);
                p.validate().unwrap();
                let mut r = request();
                r.assurance = 3;
                r.scopes = set(["read".to_string()]);
                r.destination = Some("b".into());
                r.local_lifetime_secs = 5;
                r.upstream_lifetime_secs = Some(300);
                assert!(
                    p.evaluate(&r).is_ok(),
                    "within the intersection must pass: {expect:?}"
                );
                bad(&mut r);
                assert_eq!(p.evaluate(&r), Err(expect));
            }
        }
    }

    #[test]
    fn incompatible_overlapping_rules_are_rejected_but_disjoint_selectors_are_fine() {
        let a = rule(
            "a",
            RuleKind::Allow,
            "/app/**",
            Constraints {
                scopes: Some(set(["read".to_string()])),
                ..Default::default()
            },
        );
        let b = rule(
            "b",
            RuleKind::Allow,
            "/app/key",
            Constraints {
                scopes: Some(set(["write".to_string()])),
                ..Default::default()
            },
        );
        assert_eq!(
            policy(vec![a.clone(), b.clone()]).validate(),
            Err(PolicyError::Incompatible("a".into(), "b".into()))
        );
        let mut b2 = b;
        b2.selectors.paths = set(["/other/**".to_string()]);
        assert_eq!(policy(vec![a, b2]).validate(), Ok(()));
        let modes = |m| Constraints {
            delivery_modes: Some(set([m])),
            ..Default::default()
        };
        let p = policy(vec![
            rule("a", RuleKind::Allow, "/app/*", modes(DeliveryMode::File)),
            rule(
                "b",
                RuleKind::Constrain,
                "/app/**",
                modes(DeliveryMode::CcsdProxy),
            ),
        ]);
        assert!(matches!(p.validate(), Err(PolicyError::Incompatible(..))));
    }

    /// Raising any requested value can only move permit to deny.
    #[test]
    fn raising_a_request_never_turns_a_denial_into_a_permit() {
        let p = policy(vec![
            rule(
                "a",
                RuleKind::Allow,
                "/app/**",
                Constraints {
                    max_local_lifetime_secs: Some(60),
                    max_upstream_lifetime_secs: Some(600),
                    scopes: Some(set(["read".to_string(), "write".to_string()])),
                    min_assurance: Some(2),
                    ..Default::default()
                },
            ),
            rule("b", RuleKind::Constrain, "/app/key", lifetime(300)),
        ]);
        let ok = |r: &Request| p.evaluate(r).is_ok();
        let mut base = request();
        base.assurance = 2;
        assert!(ok(&base));
        for local in 1..200u64 {
            for up in [1u64, 100, 299, 300, 301, 600, 601, 10_000] {
                let mut lo = base.clone();
                lo.local_lifetime_secs = local;
                lo.upstream_lifetime_secs = Some(up);
                let mut hi = lo.clone();
                hi.local_lifetime_secs = local + 1;
                hi.upstream_lifetime_secs = Some(up + 1);
                assert!(!(ok(&hi) && !ok(&lo)), "local {local} upstream {up}");
            }
        }
        let mut wider = base.clone();
        wider.scopes.insert("admin".into());
        assert!(!ok(&wider));
        let mut lower = base.clone();
        lower.assurance = 1;
        assert!(!ok(&lower));
    }

    #[test]
    fn constrained_fields_the_request_omits_are_denied() {
        let p = policy(vec![rule(
            "a",
            RuleKind::Allow,
            "/app/**",
            Constraints {
                max_upstream_lifetime_secs: Some(10),
                destinations: Some(set(["x".to_string()])),
                ..Default::default()
            },
        )]);
        let mut r = request();
        r.upstream_lifetime_secs = None;
        assert_eq!(p.evaluate(&r), Err(Denial::MissingValue));
        let mut r = request();
        r.upstream_lifetime_secs = Some(5);
        r.destination = None;
        assert_eq!(p.evaluate(&r), Err(Denial::MissingValue));
    }

    #[test]
    fn signed_policy_source_registration_roundtrips_and_verifies_signature() {
        let mut p = policy(vec![rule("a", RuleKind::Allow, "/app/**", lifetime(300))]);
        p.sources
            .insert("proxy-audit".into(), SourceMode::Mandatory);
        p.sources
            .insert("container-log-opt".into(), SourceMode::Optional);
        let bytes = p.encode();
        let decoded = Policy::decode(&bytes).unwrap();
        assert_eq!(decoded, p);
        assert_eq!(decoded.encode(), bytes);

        let sk = crate::keys::random_signing_key().unwrap();
        let vk = crate::keys::public_key(&sk);
        let sig = p.sign(&sk);
        assert_eq!(Policy::verify_signature(&bytes, &sig, &vk).unwrap(), p);

        let mut bad_sig = sig;
        bad_sig[0] ^= 0x01;
        assert_eq!(
            Policy::verify_signature(&bytes, &bad_sig, &vk),
            Err(PolicyError::InvalidSignature)
        );

        let other_sk = crate::keys::random_signing_key().unwrap();
        let wrong_vk = crate::keys::public_key(&other_sk);
        assert_eq!(
            Policy::verify_signature(&bytes, &sig, &wrong_vk),
            Err(PolicyError::InvalidSignature)
        );
    }
}
