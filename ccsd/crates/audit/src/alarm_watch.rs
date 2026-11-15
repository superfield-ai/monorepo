//! The verifier's alarm path for a running process (ADR 0010, ADR 0023,
//! feature `ccsd-m5-verifier-alarm-process`). [`AlarmWatch::tick`] runs
//! [`Verifier::scan`] and writes each alarm to stderr and to a 0600 alarm file
//! in the verifier's own directory, once per `(stream, height)`.
//!
//! The frozen heights are kept by the verifier's [`crate::frozen_store`], so a
//! restarted verifier raises the alarm for records an old incarnation retained
//! while no verifier ran (feature `ccsd-m5-verifier-alarm-persisted-heights`).
//! On start the watch reads the alarm file it wrote before, so a restart does
//! not raise the same `(stream, height)` twice.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::sink::{hex, unhex, StreamId};
use crate::verifier::{Alarm, Verifier};

/// One line per alarm, the text of both stderr and the alarm file.
pub fn alarm_line(a: &Alarm) -> String {
    match a {
        Alarm::OldIncarnationAdvanced { stream, sequence } => format!(
            "ALARM OldIncarnationAdvanced store={} incarnation={} epoch={} sequence={}",
            hex(&stream.store_id),
            stream.incarnation,
            stream.epoch,
            sequence
        ),
    }
}

fn parse_alarm_line(l: &str) -> Option<(StreamId, u64)> {
    let mut store = None;
    let (mut inc, mut epoch, mut seq) = (None, None, None);
    for w in l.strip_prefix("ALARM OldIncarnationAdvanced ")?.split(' ') {
        let (k, v) = w.split_once('=')?;
        match k {
            "store" => store = unhex(v).and_then(|b| <[u8; 16]>::try_from(b).ok()),
            "incarnation" => inc = v.parse().ok(),
            "epoch" => epoch = v.parse().ok(),
            "sequence" => seq = v.parse().ok(),
            _ => {}
        }
    }
    let stream = StreamId {
        store_id: store?,
        incarnation: inc?,
        epoch: epoch?,
    };
    Some((stream, seq?))
}

pub struct AlarmWatch {
    verifier: Verifier,
    file: File,
    raised: HashSet<(StreamId, u64)>,
}

impl AlarmWatch {
    /// Opens `alarm_file` for append, created 0600.
    pub fn new(verifier: Verifier, alarm_file: &Path) -> std::io::Result<Self> {
        let raised = std::fs::read_to_string(alarm_file)
            .unwrap_or_default()
            .lines()
            .filter_map(parse_alarm_line)
            .collect();
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(alarm_file)?;
        Ok(Self {
            verifier,
            file,
            raised,
        })
    }

    /// One scan. Returns the alarms newly written. A scan that cannot read
    /// the sink is written to stderr and raises nothing.
    pub fn tick(&mut self, skip_scan: bool) -> usize {
        if skip_scan {
            return 0;
        }
        let alarms = match self.verifier.scan() {
            Ok(a) => a,
            Err(e) => {
                eprintln!("verifier scan failed: {e:?}");
                return 0;
            }
        };
        let mut n = 0;
        for a in alarms {
            let Alarm::OldIncarnationAdvanced { stream, sequence } = a;
            if !self.raised.insert((stream, sequence)) {
                continue;
            }
            let line = alarm_line(&a);
            eprintln!("{line}");
            if writeln!(self.file, "{line}")
                .and_then(|_| self.file.sync_data())
                .is_err()
            {
                eprintln!("verifier cannot write its alarm file");
            }
            n += 1;
        }
        n
    }
}
