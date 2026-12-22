//! What a save adds to its own plan commit, and how a later process finds it
//! again (`ctl-hosted-plan-adapter`).
//!
//! A hosted service repeats a call when the reply was lost. The record of the
//! call must land with the call's effect or not at all, so it is a set of
//! trailers on the plan commit itself: one compare-and-swap publishes both,
//! and a plan sync carries both to every node. No file holds it, so an older
//! forgectl neither sees it nor drops it.

use std::collections::BTreeMap;
use std::path::Path;

use super::git;

/// The subject and the trailers of one save's plan commit. Without one the
/// subject is this process's argv, as ever.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitNote {
    pub subject: String,
    pub trailers: Vec<(String, String)>,
}

impl CommitNote {
    /// `Key: value` lines. A control character becomes a space, so a value
    /// cannot start a trailer of its own.
    pub(super) fn lines(&self) -> String {
        let mut out = String::new();
        for (key, value) in &self.trailers {
            let value: String = value
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            out.push_str(&format!("\n{key}: {value}"));
        }
        out
    }
}

/// The trailers of the newest plan commit that carries `key: value` as a line
/// of its own, or `None`. A command line that merely quotes the text is not
/// one: the argv a save records is a line that starts with the program's name.
pub fn find_noted_commit(
    store: &Path,
    key: &str,
    value: &str,
) -> Result<Option<BTreeMap<String, String>>, String> {
    if !git::succeeds(store, &["rev-parse", "--verify", "--quiet", "HEAD"]) {
        return Ok(None);
    }
    let wanted = format!("{key}: {value}");
    let grep = format!("--grep={wanted}");
    let log = git::output(
        store,
        &["log", "--fixed-strings", &grep, "--format=%B%x00", "HEAD"],
    )?;
    Ok(log
        .split('\0')
        .find(|body| body.lines().any(|line| line == wanted))
        .map(|body| {
            body.lines()
                .filter_map(|line| line.split_once(": "))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        }))
}
