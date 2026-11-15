//! AWS STS adapter tests against an in-process FIXTURE STS.
//!
//! No real AWS account, role or key is used. The signer is a fixture hash.
//! The core validator is the real `validate_report`.

use std::collections::BTreeSet;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use super::*;
use crate::provider::{validate_report, MintReport, Violation};
use crate::provider_github::{HttpResponse, TransportError};

const NOW: u64 = 1_000_000;
const ROLE: &str = "arn:aws:iam::123456789012:role/ccsd-fixture";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Honest,
    /// Packs no policy: the role's own permissions may apply.
    PolicyNotPacked,
    /// Gives a session longer than asked.
    LongerExpiry,
    Refused,
    ServerError,
    /// The request is lost before STS acts.
    LostBefore,
    /// STS issues, then the answer is lost.
    LostAfter,
    Garbage,
}

struct Fixture {
    mode: Mutex<Mode>,
    sessions: Mutex<u32>,
    requests: Mutex<Vec<(String, String)>>,
}

fn utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn field(body: &str, name: &str) -> Option<String> {
    body.split('&')
        .find_map(|p| p.strip_prefix(&format!("{name}=")))
        .map(String::from)
}

impl HttpTransport for &Fixture {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let body = String::from_utf8(req.body.clone()).unwrap();
        self.requests
            .lock()
            .unwrap()
            .push((req.method.to_string(), body.clone()));
        let mode = *self.mode.lock().unwrap();
        let signed = req.headers.iter().any(|(k, v)| {
            k == "Authorization" && v.ends_with(&hex(&Sha256::digest(req.body.as_slice())))
        });
        if mode == Mode::LostBefore {
            return Err(TransportError::NotSent);
        }
        if !signed || mode == Mode::Refused {
            return Ok(HttpResponse {
                status: 403,
                body: br#"{"Error":{"Code":"AccessDenied"}}"#.to_vec(),
            });
        }
        if mode == Mode::ServerError {
            return Ok(HttpResponse {
                status: 503,
                body: Vec::new(),
            });
        }
        let secs: u64 = field(&body, "DurationSeconds").unwrap().parse().unwrap();
        let mut n = self.sessions.lock().unwrap();
        *n += 1;
        if mode == Mode::LostAfter {
            return Err(TransportError::Ambiguous);
        }
        if mode == Mode::Garbage {
            return Ok(HttpResponse {
                status: 200,
                body: b"<html>".to_vec(),
            });
        }
        let life = if mode == Mode::LongerExpiry {
            secs * 2
        } else {
            secs
        };
        let packed = if mode == Mode::PolicyNotPacked { 0 } else { 31 };
        Ok(HttpResponse {
            status: 200,
            body: json!({
                "Credentials": {
                    "AccessKeyId": format!("ASIAFIXTURE{n}"),
                    "SecretAccessKey": "fixture-secret-key-7f3a",
                    "SessionToken": "fixture-session-token-c21e",
                    "Expiration": utc(NOW + life),
                },
                "PackedPolicySize": packed,
            })
            .to_string()
            .into_bytes(),
        })
    }
}

struct FixtureSigner;

impl StsSigner for FixtureSigner {
    fn sign(&self, _m: &str, _p: &str, body: &[u8]) -> Option<Vec<(String, String)>> {
        Some(vec![(
            "Authorization".into(),
            format!("FIXTURE-SIGV4 {}", hex(&Sha256::digest(body))),
        )])
    }
}

struct NoSigner;

impl StsSigner for NoSigner {
    fn sign(&self, _: &str, _: &str, _: &[u8]) -> Option<Vec<(String, String)>> {
        None
    }
}

fn fixture(mode: Mode) -> Fixture {
    Fixture {
        mode: Mutex::new(mode),
        sessions: Mutex::new(0),
        requests: Mutex::new(Vec::new()),
    }
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn adapter<S: StsSigner>(fx: &Fixture, signer: S) -> AwsSts<&Fixture, S> {
    AwsSts {
        transport: fx,
        signer,
        role_arn: ROLE.into(),
        scopes: set(&["s3:GetObject", "s3:ListBucket"]),
        max_duration_secs: 3600,
    }
}

fn intent(scopes: &[&str], secs: u64) -> MintIntent {
    MintIntent {
        operation_id: [7; 16],
        session_id: [1; 16],
        identity: "aws-role".into(),
        path: "/aws/role".into(),
        scopes: set(scopes),
        requested_upstream_secs: secs,
        issued_at: NOW,
        deadline: NOW + 10,
    }
}

fn check(a: &dyn ProviderAdapter, i: &MintIntent, g: &ProviderGrant) -> Result<(), Violation> {
    validate_report(i, &a.capabilities("aws-role").unwrap(), &g.report(), NOW)
}

#[test]
fn a_session_is_minted_with_its_own_capabilities_and_core_accepts_it() {
    let fx = fixture(Mode::Honest);
    let a = adapter(&fx, FixtureSigner);
    let caps = a.capabilities("aws-role").unwrap();
    assert_eq!(caps.revocation, RevocationMode::Unsupported);
    assert_eq!(caps.min_lifetime_secs, 900);
    assert_eq!(caps.max_lifetime_secs, 3600);
    let i = intent(&["s3:GetObject"], 900);
    let g = a.mint(&i).unwrap();
    assert_eq!(g.scope_assurance, ScopeAssurance::Verified);
    assert_eq!(g.granted_scopes, set(&["s3:GetObject"]));
    assert_eq!(g.provider_expires_at, NOW + 900);
    assert_eq!(check(&a, &i, &g), Ok(()));
    // A session policy bounded the request. No wildcard went out.
    let (_, body) = fx.requests.lock().unwrap()[0].clone();
    assert!(body.contains("Action=AssumeRole"));
    assert!(body.contains("Policy=%7B"));
    assert!(body.contains("RoleSessionName=ccsd-07070707"));
    // The secret holds the three values and prints as redacted.
    assert!(g.secret.windows(12).any(|w| w == b"SessionToken"));
    assert!(!format!("{g:?}").contains("fixture-secret"));
}

#[test]
fn revoke_reports_unsupported_sends_nothing_and_never_says_revoked() {
    let fx = fixture(Mode::Honest);
    let a = adapter(&fx, FixtureSigner);
    let g = a.mint(&intent(&["s3:GetObject"], 900)).unwrap();
    let before = fx.requests.lock().unwrap().len();
    for _ in 0..3 {
        assert_eq!(a.revoke(&g.handle, &[7; 16]), RevokeOutcome::Unsupported);
    }
    assert_eq!(fx.requests.lock().unwrap().len(), before);
    // The report carries the provider expiry the copy stays valid until.
    assert_eq!(g.report().provider_expires_at, NOW + 900);
}

#[test]
fn a_scope_outside_the_role_is_dropped_and_the_narrower_grant_is_reported() {
    let fx = fixture(Mode::Honest);
    let a = adapter(&fx, FixtureSigner);
    let i = intent(&["s3:GetObject", "iam:CreateUser"], 900);
    let g = a.mint(&i).unwrap();
    assert_eq!(g.granted_scopes, set(&["s3:GetObject"]));
    assert_eq!(g.scope_assurance, ScopeAssurance::Verified);
    assert_eq!(check(&a, &i, &g), Ok(()));
    let (_, body) = fx.requests.lock().unwrap()[0].clone();
    assert!(!body.contains("CreateUser"));
    // Nothing inside the ceiling sends nothing.
    let n = fx.requests.lock().unwrap().len();
    assert!(matches!(
        a.mint(&intent(&["iam:CreateUser"], 900)),
        Err(ProviderError::NotIssued)
    ));
    assert_eq!(fx.requests.lock().unwrap().len(), n);
}

#[test]
fn a_policy_that_was_not_packed_is_unverified_and_core_rejects_it() {
    let fx = fixture(Mode::PolicyNotPacked);
    let a = adapter(&fx, FixtureSigner);
    let i = intent(&["s3:GetObject"], 900);
    let g = a.mint(&i).unwrap();
    assert_eq!(g.scope_assurance, ScopeAssurance::Unverified);
    assert!(g.granted_scopes.is_empty());
    assert_eq!(check(&a, &i, &g), Err(Violation::ScopeUnverified));
}

#[test]
fn a_longer_session_than_reserved_is_rejected_by_core() {
    let fx = fixture(Mode::LongerExpiry);
    let a = adapter(&fx, FixtureSigner);
    let i = intent(&["s3:GetObject"], 900);
    let g = a.mint(&i).unwrap();
    assert_eq!(g.provider_expires_at, NOW + 1800);
    assert_eq!(check(&a, &i, &g), Err(Violation::ExpiryTooLong));
}

#[test]
fn durations_outside_sts_and_role_bounds_are_never_sent() {
    let fx = fixture(Mode::Honest);
    let a = adapter(&fx, FixtureSigner);
    for secs in [899, 3601, 0] {
        assert!(matches!(
            a.mint(&intent(&["s3:GetObject"], secs)),
            Err(ProviderError::NotIssued)
        ));
    }
    assert!(fx.requests.lock().unwrap().is_empty());
}

#[test]
fn malformed_and_wildcard_scopes_are_never_sent() {
    let fx = fixture(Mode::Honest);
    let a = adapter(&fx, FixtureSigner);
    for bad in ["s3:*", "s3", "S3:GetObject", "s3:Get Object", ":x", "s3:"] {
        assert!(
            matches!(
                a.mint(&intent(&["s3:GetObject", bad], 900)),
                Err(ProviderError::NotIssued)
            ),
            "{bad}"
        );
    }
    assert!(fx.requests.lock().unwrap().is_empty());
}

#[test]
fn refusals_and_lost_requests_map_to_not_issued_or_ambiguous() {
    let i = intent(&["s3:GetObject"], 900);
    for (mode, ambiguous) in [
        (Mode::Refused, false),
        (Mode::LostBefore, false),
        (Mode::ServerError, true),
        (Mode::LostAfter, true),
        (Mode::Garbage, true),
    ] {
        let fx = fixture(mode);
        let a = adapter(&fx, FixtureSigner);
        let e = a.mint(&i).err().unwrap();
        assert_eq!(e == ProviderError::Ambiguous, ambiguous);
    }
    // No signer, no request.
    let fx = fixture(Mode::Honest);
    assert!(matches!(
        adapter(&fx, NoSigner).mint(&i),
        Err(ProviderError::NotIssued)
    ));
    assert!(fx.requests.lock().unwrap().is_empty());
    // An ambiguous mint cannot be reconciled: inspect is unsupported.
    assert!(matches!(
        adapter(&fx, FixtureSigner).inspect(&[7; 16]),
        crate::provider::InspectOutcome::Unsupported
    ));
}

/// The adapter with its report widened, as a fixture that grants more than asked.
struct Widened<'a>(&'a AwsSts<&'a Fixture, FixtureSigner>);

impl ProviderAdapter for Widened<'_> {
    fn capabilities(&self, id: &str) -> Option<ProviderCapabilities> {
        self.0.capabilities(id)
    }
    fn mint(&self, i: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        let mut g = self.0.mint(i)?;
        g.granted_scopes.insert("s3:ListBucket".into());
        Ok(g)
    }
    fn revoke(&self, h: &[u8], o: &[u8; 16]) -> RevokeOutcome {
        self.0.revoke(h, o)
    }
}

#[test]
fn defeat_run_a_fixture_that_grants_more_than_asked_is_rejected_by_validate_report() {
    let fx = fixture(Mode::Honest);
    let a = adapter(&fx, FixtureSigner);
    let w = Widened(&a);
    let i = intent(&["s3:GetObject"], 900);
    let g = w.mint(&i).unwrap();
    assert!(g.granted_scopes.contains("s3:ListBucket"));
    // ListBucket is inside the role, so only the request bound catches it.
    assert_eq!(check(&w, &i, &g), Err(Violation::ScopeBroader));
    // Without the check the broader grant would stand: the report is verified.
    let r: MintReport = g.report();
    assert_eq!(r.scope_assurance, ScopeAssurance::Verified);
    assert!(!r.granted_scopes.is_subset(&i.scopes));
}
