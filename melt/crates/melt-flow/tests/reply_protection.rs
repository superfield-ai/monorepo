//! Step replies at rest, under both choices a product can take (`melt_flow::reply_protection`).
//!
//! `Stored` is the log store boundary as `log_ops` runs it: every `encode_line` line is sealed before it is kept and
//! opened before it is replayed. A three-step flow runs on the real driver, parks at a pending step, and a second
//! driver replays the stored log, adopts the pending work and finishes. Then:
//!
//! - encrypted: no stored record holds a reply's text, and replay, adoption and the done payload see every reply whole;
//! - kept out: the rows hold only a digest and the vault's reference, and replay, adoption and the done payload work;
//! - a sealed reply moved to another row does not open, a vault that answers another text is refused, a sealed record
//!   is never decoded as an empty reply, and a record stored before sealing still replays.
//!
//! The key service is melt-data's (`melt_cred::kms::Kms`). No Postgres and no `api-server` feature, so the `ci`
//! lane's plain `cargo test -p melt-flow` runs this file. `tests/host_flow.rs` runs the same choices through the real
//! `log_ops` and Postgres, locally only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use forge_flow::event_log::{decode_line, encode_line, LogRecord};
use forge_flow::{
    parse_flow_yaml, Driver, Ended, LogStore, PortCall, PortReply, PromptPort, Start,
};
use forge_flow_model::reduce::Verdict;
use forge_flow_model::spend::Spend;
use melt_cred::kms::{Kms, KEY_LEN};
use melt_flow::host::{DonePayload, DoneReply};
use melt_flow::reply_protection::{
    ReplyAt, ReplyCipher, ReplyProtection, ReplyVault, SealError, DEFAULT_REPLY_KEY_ID,
};
use serde_json::Value;

const TENANT: &str = "acme";
const EXEC: &str = "exec-1";

const FLOW: &str = "name: three\nsteps:\n  - id: s1\n    prompt: one\n    default: b2\n  - id: b2\n    prompt: two\n    default: s3\n  - id: s3\n    prompt: three\n";

/// The reply a step answers. Each is told apart, and none can appear in a record by chance.
fn reply_of(step: &str) -> String {
    format!("confidential knowledge base answer for {step}")
}

/// melt-data's key service, as the cipher the log seals with.
struct KeyService(Kms);

impl ReplyCipher for KeyService {
    fn encrypt(&self, key_id: &str, context: &str, plaintext: &[u8]) -> Result<String, String> {
        self.0
            .encrypt(key_id, context, plaintext)
            .map_err(|e| e.to_string())
    }
    fn decrypt(&self, key_id: &str, context: &str, envelope: &str) -> Result<Vec<u8>, String> {
        self.0
            .decrypt(key_id, context, envelope)
            .map(|p| p.to_vec())
            .map_err(|e| e.to_string())
    }
}

fn encrypted() -> ReplyProtection {
    ReplyProtection::encrypted(Arc::new(KeyService(
        Kms::new(vec![(1, [9u8; KEY_LEN])]).unwrap(),
    )))
}

/// A product-side store: replies by reference. `tamper` makes it answer another text.
#[derive(Default)]
struct Vault {
    replies: Mutex<HashMap<String, String>>,
    tamper: Mutex<bool>,
}

impl ReplyVault for Vault {
    fn put(&self, at: &ReplyAt<'_>, reply: &str) -> Result<String, String> {
        let reference = format!("{}/{}/{}", at.tenant, at.execution, at.seq);
        self.replies
            .lock()
            .unwrap()
            .insert(reference.clone(), reply.to_string());
        Ok(reference)
    }
    fn get(&self, _: &ReplyAt<'_>, reference: &str) -> Result<String, String> {
        let reply = self
            .replies
            .lock()
            .unwrap()
            .get(reference)
            .cloned()
            .ok_or_else(|| format!("no reply {reference}"))?;
        Ok(if *self.tamper.lock().unwrap() {
            format!("{reply} (altered)")
        } else {
            reply
        })
    }
}

/// The log store boundary as `log_ops` runs it: lines are sealed on the way in and opened on the way out.
struct Stored {
    replies: ReplyProtection,
    rows: Vec<String>,
}

impl LogStore for Stored {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        self.rows
            .iter()
            .map(|row| {
                let line = self
                    .replies
                    .open(TENANT, EXEC, row)
                    .map_err(|e| e.to_string())?;
                decode_line(&line).map_err(|e| e.to_string())
            })
            .collect()
    }
    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        for record in records {
            if record.seq < self.rows.len() as u64 {
                continue;
            }
            let row = self
                .replies
                .seal(TENANT, EXEC, &encode_line(record))
                .map_err(|e| e.to_string())?;
            self.rows.push(row);
        }
        Ok(())
    }
}

/// Answers each step with its own reply. Step `b2` is outside work: a first issue answers pending, and a reissue
/// with the logged handle adopts it.
#[derive(Default)]
struct Port {
    submitted: usize,
    adopted: usize,
}

impl PromptPort for Port {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        let step = call.key.step_id.as_str();
        if step == "b2" {
            match call.handle {
                None => {
                    self.submitted += 1;
                    return PortReply::Pending {
                        handle: "batch-b2".into(),
                    };
                }
                Some(handle) => {
                    assert_eq!(handle, "batch-b2", "the replayed handle is the logged one");
                    self.adopted += 1;
                }
            }
        }
        PortReply::Finished {
            reply: reply_of(step),
            spend: Spend::default(),
            node: None,
        }
    }
}

/// Run the flow to its park, then on a fresh driver and port replay the stored log to the end. Returns the store,
/// the second port and the done payload.
fn park_then_finish(replies: ReplyProtection) -> (Stored, Port, DonePayload) {
    let flow = parse_flow_yaml(FLOW).unwrap();
    let start = Start {
        exec_id: EXEC.into(),
        ..Start::default()
    };
    let mut log = Stored {
        replies,
        rows: Vec::new(),
    };
    let mut first = Port::default();
    let report = Driver::new(&flow, &mut first, None, &mut log)
        .run(&start)
        .unwrap();
    assert!(
        matches!(report.ended, Ended::Waiting { .. }),
        "{:?}",
        report.ended
    );
    assert_eq!(first.submitted, 1);
    let mut second = Port::default();
    let report = Driver::new(&flow, &mut second, None, &mut log)
        .run(&start)
        .unwrap();
    let Ended::Done { outcome } = report.ended else {
        panic!("the flow did not finish: {:?}", report.ended);
    };
    let payload = DonePayload::decode(
        &DonePayload::from_log(EXEC, &outcome, &log.replay().unwrap()).encode(),
    )
    .unwrap();
    (log, second, payload)
}

fn assert_replays_whole(port: &Port, payload: &DonePayload) {
    assert_eq!(port.submitted, 0, "the reissue submitted nothing");
    assert_eq!(port.adopted, 1, "the reissue adopted the logged work");
    let want: Vec<DoneReply> = ["s1", "b2", "s3"]
        .iter()
        .map(|step| DoneReply {
            attempt: 1,
            response: reply_of(step),
            step: step.to_string(),
            verdict: Verdict::Finished,
        })
        .collect();
    assert_eq!(payload.replies, want);
}

/// The stored `step_finished` rows, parsed.
fn finished_rows(log: &Stored) -> Vec<Value> {
    log.rows
        .iter()
        .map(|row| serde_json::from_str::<Value>(row).unwrap())
        .filter(|v| v["event"] == "step_finished")
        .collect()
}

#[test]
fn encrypted_replies_are_ciphertext_at_rest_and_replay_whole() {
    let (log, port, payload) = park_then_finish(encrypted());
    for row in &log.rows {
        for step in ["s1", "b2", "s3"] {
            assert!(
                !row.contains(&reply_of(step)),
                "a stored record holds the reply of {step}: {row}"
            );
        }
        assert!(!row.contains("confidential"), "{row}");
    }
    let rows = finished_rows(&log);
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert!(row.get("reply").is_none(), "{row}");
        assert_eq!(row["reply_protection"]["v"], 1);
        assert_eq!(row["reply_protection"]["kind"], "encrypted");
        assert_eq!(row["reply_protection"]["key_id"], DEFAULT_REPLY_KEY_ID);
    }
    assert_replays_whole(&port, &payload);
}

#[test]
fn kept_out_replies_leave_a_digest_and_reference_and_replay_whole() {
    let vault = Arc::new(Vault::default());
    let (log, port, payload) = park_then_finish(ReplyProtection::kept_out(vault.clone()));
    for row in &log.rows {
        assert!(!row.contains("confidential"), "{row}");
    }
    let rows = finished_rows(&log);
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert!(row.get("reply").is_none(), "{row}");
        let sealed = &row["reply_protection"];
        assert_eq!(sealed["kind"], "kept_out");
        assert_eq!(sealed["sha256"].as_str().map(str::len), Some(64), "{row}");
        assert!(sealed["reference"].is_string(), "{row}");
    }
    assert_eq!(vault.replies.lock().unwrap().len(), 3);
    assert_replays_whole(&port, &payload);
}

#[test]
fn a_sealed_reply_moved_to_another_row_does_not_open() {
    let replies = encrypted();
    let (log, _, _) = park_then_finish(replies.clone());
    let row = log
        .rows
        .iter()
        .find(|r| r.contains("reply_protection"))
        .unwrap();
    assert!(replies.open(TENANT, EXEC, row).is_ok());
    assert!(matches!(
        replies.open(TENANT, "exec-2", row),
        Err(SealError::Cipher(_))
    ));
    assert!(matches!(
        replies.open("other-tenant", EXEC, row),
        Err(SealError::Cipher(_))
    ));
}

#[test]
fn a_vault_that_answers_another_reply_is_refused() {
    let vault = Arc::new(Vault::default());
    let (log, _, _) = park_then_finish(ReplyProtection::kept_out(vault.clone()));
    *vault.tamper.lock().unwrap() = true;
    let mut log = log;
    let err = log.replay().unwrap_err();
    assert!(err.contains("does not match its digest"), "{err}");
}

#[test]
fn a_sealed_record_is_never_decoded_as_an_empty_reply() {
    let (log, _, _) = park_then_finish(encrypted());
    for row in finished_rows(&log) {
        assert!(decode_line(&row.to_string()).is_err(), "{row}");
    }
}

#[test]
fn a_record_from_the_other_choice_is_refused_by_name() {
    let (log, _, _) = park_then_finish(encrypted());
    let row = log
        .rows
        .iter()
        .find(|r| r.contains("reply_protection"))
        .unwrap();
    let kept_out = ReplyProtection::kept_out(Arc::new(Vault::default()));
    assert_eq!(
        kept_out.open(TENANT, EXEC, row),
        Err(SealError::OtherProtection("encrypted".into()))
    );
}

#[test]
fn a_record_stored_before_sealing_and_every_other_record_are_kept_as_they_are() {
    let flow = parse_flow_yaml(FLOW).unwrap();
    let mut plain = forge_flow::MemLog::default();
    let start = Start {
        exec_id: EXEC.into(),
        ..Start::default()
    };
    Driver::new(&flow, &mut Port::default(), None, &mut plain)
        .run(&start)
        .unwrap();
    let replies = encrypted();
    for record in plain.replay().unwrap() {
        let line = encode_line(&record);
        assert_eq!(replies.open(TENANT, EXEC, &line).unwrap(), line);
        let sealed = replies.seal(TENANT, EXEC, &line).unwrap();
        if line.contains("\"step_finished\"") {
            assert_ne!(sealed, line);
        } else {
            assert_eq!(sealed, line);
        }
    }
}
