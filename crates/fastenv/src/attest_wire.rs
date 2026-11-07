// attest_wire.rs — the CCSD lifecycle watcher's frames on the version 1 wire (feature
// `fastenv-serves-attest-and-receipt`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "attest and the receipt frame, as implemented"
//   - docs/technical/runtime-architecture/07-credentials-ccsd.md, "Activation protocol", steps 5 and 6
//   - ccsd/docs/architecture.md, the session-binding row
//
// Decided from canon, 6 November 2026 (the owner delegates technical calls). Chapter 7 says a
// dedicated CCSD lifecycle watcher "may query fastenv's scoped attestation/snapshot interface without
// acquiring launch or exec authority", and that the receipt "is a new typed credential-protocol
// message". So the receipt is `ccsd-protocol` message type 66, and this file serves three frames on
// the version 1 connection, each a read-shaped request family like the agent frames:
//
//   - `attest` names one incarnation and returns its prepared record and process identity: the
//     domain, deployment, service id, generation, digest, nonce, the journalled boot id, PID, start
//     time and cgroup, the lifecycle state, and when this daemon read it.
//   - `attest_snapshot` returns the state of every incarnation that holds a prepared record, with
//     the journal revision as a sequence that never decreases.
//   - `present_receipt` carries one `ccsd-protocol` frame payload, hex encoded, whose message must be
//     the type 66 receipt. It hands the receipt to the next `activate` of the named incarnation, as
//     `Server::present_receipt` does in process. It verifies and consumes nothing: `activate` does
//     both, before the barrier is released. Since 7 November 2026 (feature
//     `ccsd-env-release-wire-message`) the frame may instead carry the type 71
//     `ActivationReceiptEnv`: the receipt and the variables CCSD released for the same incarnation
//     and nonce under the lower-security environment opt-in (ccsd ADR 0012). It is handed over as
//     `Server::present_receipt_with_env` does in process, with the same refusals. The decoded
//     values are copied once into the `ReleaseEnv` and the decoded frame is dropped, which zeroes
//     its `SecretBytes`. Nothing here logs or returns a value.
//
// Rules this file keeps:
//   - Authority is the socket grant's op table (`attest`, `attest_snapshot`, `present_receipt`),
//     never a request field. None of the three launches, execs, signals or reads a secret.
//   - Only a daemon with an enrolled receipt issuer (`Config::activation`) serves or advertises them.
//   - An incarnation with no prepared record is `not_found`: a workload this daemon did not prepare
//     under `ccsd-proxy`, such as one on Melt's legacy launcher, has nothing to attest.
//   - A frame that does not decode, or decodes to another message type, is refused by name.

use serde_json::{json, Value};

use crate::activation::{self, Activation, PreparedRecord};
use crate::backend::{IncarnationId, Lifecycle, Refusal};
use crate::journal::Journal;

/// The three frames, advertised only by a daemon with an enrolled receipt issuer.
pub const ATTEST_QUERIES: [&str; 3] = ["attest", "attest_snapshot", "present_receipt"];

/// Whether `q` is one of this file's frames.
pub fn is_attest_query(q: &str) -> bool {
    ATTEST_QUERIES.contains(&q)
}

/// Why a frame was not answered with a result.
#[derive(Debug)]
pub enum AttestFail {
    Refused(Refusal),
    NotFound(String),
}

/// The lifecycle as the wire names it (`prepared`, `running`, ...).
fn lifecycle_name(l: Lifecycle) -> String {
    serde_json::to_value(l)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "uncertain".into())
}

fn incarnation_of(req: &Value) -> Result<IncarnationId, AttestFail> {
    req.get("incarnation")
        .and_then(Value::as_str)
        .and_then(|s| IncarnationId::parse(s).ok())
        .ok_or_else(|| {
            AttestFail::Refused(Refusal::new(
                "incarnation",
                "not an incarnation id",
                Some("attest"),
            ))
        })
}

fn record_view(rec: &PreparedRecord, journal: &Journal, now_ms: u64) -> Value {
    let view = IncarnationId::parse(&rec.incarnation)
        .ok()
        .and_then(|id| journal.incarnation(&id));
    let state = view
        .as_ref()
        .map_or_else(|| "uncertain".to_owned(), |v| lifecycle_name(v.lifecycle));
    let identity = view.and_then(|v| v.identity);
    json!({
        "incarnation": rec.incarnation,
        "state": state,
        "domain": rec.domain,
        "deployment": rec.deployment,
        "service_id": hex::encode(rec.service_id),
        "generation": rec.generation,
        "digest": hex::encode(rec.digest),
        "nonce": hex::encode(rec.nonce),
        "policy_epoch": rec.policy_epoch,
        "boot_id": identity.as_ref().map(|i| i.boot_id.clone()),
        "pid": identity.as_ref().map(|i| i.pid),
        "start_time": identity.as_ref().map(|i| i.start_time),
        "cgroup": identity.as_ref().map(|i| i.cgroup.clone()),
        "observed_at_ms": now_ms,
    })
}

/// `attest`: the prepared record and process identity of one incarnation, read now.
pub fn attest(
    a: &Activation,
    journal: &Journal,
    req: &Value,
    now_ms: u64,
) -> Result<Value, AttestFail> {
    let inc = incarnation_of(req)?;
    let rec = a.prepared(inc.as_str()).ok_or_else(|| {
        AttestFail::NotFound(format!(
            "no prepared record for incarnation {}: it was not prepared here under ccsd-proxy",
            inc.as_str()
        ))
    })?;
    Ok(record_view(&rec, journal, now_ms))
}

/// `attest_snapshot`: every incarnation that holds a prepared record, and its state now.
pub fn snapshot(a: &Activation, journal: &Journal, now_ms: u64) -> Value {
    let mut incarnations = serde_json::Map::new();
    for rec in a.prepared_all() {
        let state = IncarnationId::parse(&rec.incarnation)
            .ok()
            .and_then(|id| journal.incarnation(&id))
            .map_or_else(|| "uncertain".to_owned(), |v| lifecycle_name(v.lifecycle));
        incarnations.insert(rec.incarnation.clone(), Value::String(state));
    }
    json!({
        "seq": journal.snapshot("").revision,
        "observed_at_ms": now_ms,
        "incarnations": incarnations,
    })
}

/// What a `present_receipt` frame carries: the type 66 receipt alone, or the type 71 receipt with
/// the environment CCSD released for the same incarnation.
#[derive(Debug)]
pub enum Presented {
    Receipt(activation::ActivationReceipt),
    WithEnv(activation::ActivationReceipt, activation::ReleaseEnv),
}

/// Decode the `receipt` field: hex of one `ccsd-protocol` frame payload carrying message type 66.
pub fn decode_receipt(req: &Value) -> Result<activation::ActivationReceipt, Refusal> {
    match decode_presented(req)? {
        Presented::Receipt(r) => Ok(r),
        Presented::WithEnv(..) => Err(Refusal::new(
            "receipt",
            &format!(
                "receipt-wrong-message: message type {} is not the activation receipt ({})",
                ccsd_protocol::message_type::ACTIVATION_RECEIPT_ENV,
                ccsd_protocol::message_type::ACTIVATION_RECEIPT
            ),
            Some("activation-receipt"),
        )),
    }
}

/// Decode the `receipt` field: hex of one `ccsd-protocol` frame payload carrying message type 66,
/// or type 71 with its release environment.
pub fn decode_presented(req: &Value) -> Result<Presented, Refusal> {
    let bad = |why: &str| Refusal::new("receipt", why, Some("activation-receipt"));
    let mut payload = req
        .get("receipt")
        .and_then(Value::as_str)
        .and_then(|h| hex::decode(h).ok())
        .ok_or_else(|| {
            bad("receipt-not-hex: the receipt is hex of a ccsd-protocol frame payload")
        })?;
    let decoded = ccsd_protocol::Frame::decode_payload(&payload);
    // The payload of a type 71 frame holds the values: wipe it once decoded.
    crate::launcher::barrier::wipe(&mut payload);
    let frame = decoded.map_err(|e| bad(&format!("receipt-malformed: {e}")))?;
    match frame.message {
        ccsd_protocol::Message::ActivationReceipt(w) => Ok(Presented::Receipt(receipt_of(w))),
        ccsd_protocol::Message::ActivationReceiptEnv(e) => {
            let mut env = activation::ReleaseEnv::new(e.incarnation_id, e.nonce);
            for v in &e.entries {
                env.push(&v.name, v.value.expose()).map_err(|f| {
                    Refusal::new(
                        "activation.release_env",
                        f.name(),
                        Some("activation-receipt"),
                    )
                })?;
            }
            Ok(Presented::WithEnv(receipt_of(e.receipt.clone()), env))
        }
        other => Err(bad(&format!(
            "receipt-wrong-message: message type {} is not the activation receipt ({}) or the \
             environment release ({})",
            other.message_type(),
            ccsd_protocol::message_type::ACTIVATION_RECEIPT,
            ccsd_protocol::message_type::ACTIVATION_RECEIPT_ENV
        ))),
    }
}

fn receipt_of(w: ccsd_protocol::ActivationReceipt) -> activation::ActivationReceipt {
    activation::ActivationReceipt {
        body: activation::ReceiptBody {
            issuer_id: w.issuer_id,
            key_epoch: w.key_epoch,
            audience: w.audience,
            domain: w.domain,
            deployment: w.deployment,
            service_id: w.service_id,
            generation: w.generation,
            incarnation_id: w.incarnation_id,
            digest: w.digest,
            nonce: w.nonce,
            session_id: w.session_id,
            policy_epoch: w.policy_epoch,
            issued_at: w.issued_at,
            expires_at: w.expires_at,
        },
        signature: w.signature,
    }
}

/// The incarnation a `present_receipt` frame names.
pub fn present_target(req: &Value) -> Result<IncarnationId, AttestFail> {
    incarnation_of(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire_receipt() -> ccsd_protocol::ActivationReceipt {
        ccsd_protocol::ActivationReceipt {
            issuer_id: [7; 16],
            key_epoch: 3,
            audience: "a".into(),
            domain: "d".into(),
            deployment: "shop".into(),
            service_id: [1; 16],
            generation: 1,
            incarnation_id: [2; 16],
            digest: [4; 32],
            nonce: [3; 16],
            session_id: [5; 16],
            policy_epoch: 9,
            issued_at: 100,
            expires_at: 110,
            signature: [6; 64],
        }
    }

    #[test]
    fn a_type_66_frame_decodes_to_the_receipt_activate_verifies() {
        let payload = ccsd_protocol::Frame {
            request_id: [0; 16],
            message: ccsd_protocol::Message::ActivationReceipt(wire_receipt()),
        }
        .encode_payload();
        let r = decode_receipt(&json!({"receipt": hex::encode(payload)})).unwrap();
        assert_eq!(r.body.incarnation_id, [2; 16]);
        assert_eq!(r.body.policy_epoch, 9);
        assert_eq!(r.signature, [6; 64]);
    }

    #[test]
    fn a_type_71_frame_decodes_to_the_receipt_and_its_release_environment() {
        let payload = ccsd_protocol::Frame {
            request_id: [0; 16],
            message: ccsd_protocol::Message::ActivationReceiptEnv(
                ccsd_protocol::ActivationReceiptEnv {
                    receipt: wire_receipt(),
                    incarnation_id: [2; 16],
                    nonce: [3; 16],
                    entries: vec![ccsd_protocol::EnvVar {
                        name: "MELT_DB_PASSWORD".into(),
                        value: ccsd_protocol::SecretBytes::new(b"SYNTHETIC-71".to_vec()),
                    }],
                },
            ),
        }
        .encode_payload();
        let req = json!({"receipt": hex::encode(&payload)});
        let Presented::WithEnv(r, env) = decode_presented(&req).unwrap() else {
            panic!("not a release environment");
        };
        assert_eq!(r.body.incarnation_id, [2; 16]);
        assert_eq!(env.incarnation_id, [2; 16]);
        assert_eq!(env.nonce, [3; 16]);
        assert_eq!(env.names(), &["MELT_DB_PASSWORD".to_owned()]);
        assert!(!format!("{env:?}").contains("SYNTHETIC"));
        // The receipt-only decoder refuses it by name: it never drops the variables silently.
        let e = decode_receipt(&req).unwrap_err();
        assert!(e.reason.starts_with("receipt-wrong-message"), "{e:?}");
    }

    #[test]
    fn a_type_71_frame_with_a_name_the_loader_owns_is_refused_by_name() {
        let payload = ccsd_protocol::Frame {
            request_id: [0; 16],
            message: ccsd_protocol::Message::ActivationReceiptEnv(
                ccsd_protocol::ActivationReceiptEnv {
                    receipt: wire_receipt(),
                    incarnation_id: [2; 16],
                    nonce: [3; 16],
                    entries: vec![ccsd_protocol::EnvVar {
                        name: "LD_PRELOAD".into(),
                        value: ccsd_protocol::SecretBytes::new(b"/x.so".to_vec()),
                    }],
                },
            ),
        }
        .encode_payload();
        let e = decode_presented(&json!({"receipt": hex::encode(payload)})).unwrap_err();
        assert_eq!(e.reason, "release-env-bad-name", "{e:?}");
    }

    #[test]
    fn another_message_type_or_bad_bytes_are_refused_by_name() {
        let ping = ccsd_protocol::Frame {
            request_id: [0; 16],
            message: ccsd_protocol::Message::Ping(vec![1]),
        }
        .encode_payload();
        let e = decode_receipt(&json!({"receipt": hex::encode(ping)})).unwrap_err();
        assert!(e.reason.starts_with("receipt-wrong-message"), "{e:?}");
        let e = decode_receipt(&json!({"receipt": "zz"})).unwrap_err();
        assert!(e.reason.starts_with("receipt-not-hex"), "{e:?}");
        let e = decode_receipt(&json!({"receipt": "00"})).unwrap_err();
        assert!(e.reason.starts_with("receipt-malformed"), "{e:?}");
    }
}
