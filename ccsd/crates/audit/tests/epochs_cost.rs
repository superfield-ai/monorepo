//! The cost of core's epochs answer does not grow with the journal (ADR 0032,
//! feature `ccsd-audit-shipping-keeps-pace-under-load`).
//!
//! Before each receipt the verifier asks core for the stream epochs. Core once
//! answered by replaying its whole journal, so a receipt cost time in
//! proportion to the journal, and shipping slowed as the journal grew. Core now
//! keeps the epochs as it appends. This test fills the stopped core's journal
//! with 2,000 and then with 100,000 signed records of one epoch, restarts the
//! real `ccsd`, and times the real `AuditEpochsRequest` over its socket. The
//! two medians must differ by less than a factor of 2.
//!
//! Tier: local, one UID, one host. Timing is of the answer, not of the host,
//! so the two runs are on the same host a moment apart and the load average is
//! printed with each.

mod common;
#[path = "common/harness.rs"]
mod harness;

use std::time::{Duration, Instant};

use ccsd_core::audit::{AuditRecord, AuditSigner};
use ccsd_core::journal::{replay_readonly, Event, Journal};
use ccsd_protocol::Message;
use harness::stack;

/// Appends audit records to the journal of a stopped core until its newest
/// epoch holds `total`, continuing the chain from the last record.
fn fill(journal: &std::path::Path, total: u64) {
    let (mut last, mut seq, mut template): (Option<[u8; 32]>, u64, Option<AuditRecord>) =
        (None, 0, None);
    replay_readonly(journal, |_, a| {
        if let Some(sa) = a {
            let rec = AuditRecord::decode(&sa.bytes).unwrap();
            last = Some(sa.hash());
            seq = rec.sequence;
            template = Some(rec);
        }
        Ok(())
    })
    .unwrap();
    let template = template.expect("core made an audit record");
    let signer = AuditSigner::generate().unwrap();
    let mut j = Journal::open(journal, |_, _| Ok(())).unwrap();
    let mut prev = last.unwrap();
    while seq < total {
        seq += 1;
        let rec = AuditRecord {
            sequence: seq,
            prev_hash: prev,
            event_id: [seq as u8; 16],
            ..template.clone()
        };
        let signed = signer.sign(&rec);
        prev = signed.hash();
        j.write(&Event::AuditOnly { time: rec.time }, Some(&signed))
            .unwrap();
    }
    j.append(
        &Event::CleanShutdown {
            time: template.time,
        },
        None,
    )
    .unwrap();
}

fn epochs_median(s: &harness::Stack, asks: usize) -> (Duration, u64) {
    let mut times = Vec::new();
    let mut records = 0;
    for _ in 0..asks {
        let t = Instant::now();
        let Message::AuditEpochs { epochs } = s.call(Message::AuditEpochsRequest) else {
            panic!("not an epochs answer");
        };
        times.push(t.elapsed());
        records = epochs.iter().map(|e| e.records).max().unwrap_or(0);
    }
    times.sort();
    (times[times.len() / 2], records)
}

fn load() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .map(|l| l.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

#[test]
fn the_epochs_answer_does_not_grow_with_the_journal() {
    let mut s = stack("epochs-cost", false, true, false);
    s.prepare();
    s.stop_core();
    fill(&s.journal, 2_000);
    s.start_core();
    let (small, n_small) = epochs_median(&s, 31);
    let load_small = load();
    assert_eq!(n_small, 2_000);
    s.stop_core();
    fill(&s.journal, 100_000);
    s.start_core();
    let (big, n_big) = epochs_median(&s, 31);
    let load_big = load();
    assert_eq!(n_big, 100_000);
    println!(
        "epochs: records=2000 median={small:?} load=[{load_small}] records=100000 median={big:?} load=[{load_big}]"
    );
    // A floor of 2 ms keeps socket and scheduler noise from deciding a
    // sub-millisecond answer.
    let floor = Duration::from_millis(2);
    assert!(
        big < small.max(floor) * 2,
        "the epochs answer grew with the journal: {small:?} at 2,000, {big:?} at 100,000"
    );
}
