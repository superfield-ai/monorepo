// Included into `sidecar.rs` (`include!`): the merge half of the sidecar
// module. Private items here are private to that module, exactly as before
// the split.

/// Every key any of the three objects holds, in one order that does not depend
/// on which of them held it — these files are rewritten after every agent turn
/// and a file that reorders itself every time is a file nobody can diff.
fn union(
    base: &Map<String, Value>,
    mine: &Map<String, Value>,
    theirs: &Map<String, Value>,
) -> Vec<String> {
    let mut keys: Vec<String> = base
        .keys()
        .chain(mine.keys())
        .chain(theirs.keys())
        .cloned()
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// One entity's worth of a decision, applied to every key of a map.
///
/// The rule is the same one the plan files' baseline encodes: *we changed it*
/// means our value, and we changed it exactly when it differs from what we
/// read. Everything else — including a key that has appeared on disk since we
/// loaded, and including a key we never had at all — is theirs. A key we read
/// and no longer have is one we deleted, and it stays deleted: that is a
/// `release-claim` or a feature that went back to its defaults, and undoing it
/// would resurrect a lease.
fn merge_entries(
    base: Option<&Value>,
    mine: Option<&Value>,
    theirs: Option<&Value>,
) -> Option<Value> {
    let (Some(mine_o), Some(theirs_o)) = (object(mine), object(theirs)) else {
        return merge_whole(base, mine, theirs);
    };
    let empty = Map::new();
    let base_o = object(base).unwrap_or(&empty);
    let mut merged = Map::new();
    for key in union(base_o, mine_o, theirs_o) {
        let chosen = if mine_o.get(&key) == base_o.get(&key) {
            theirs_o.get(&key).cloned()
        } else {
            mine_o
                .get(&key)
                .map(|m| with_their_lease(base_o.get(&key), m, theirs_o.get(&key)))
        };
        if let Some(value) = chosen {
            merged.insert(key, value);
        }
    }
    Some(Value::Object(merged))
}

/// The two fields of a feature's record that are a *lease*, not derived
/// state: who holds the feature and since when.
const LEASE_FIELDS: [&str; 3] = ["claimed_by", "claimed_at", "claim_holder"];

/// Our record for one entry we changed, with the lease fields taken from
/// `theirs` whenever *we* did not touch them (`sync-all-clobbers-renewed-claim`).
///
/// The entry is still the unit for everything derived — CI facts, branch
/// facts, verdicts — exactly as the contended-entry rule says: last writer
/// wins and a field-level merge cannot tell a false from an absence. The
/// lease is different in kind. A `sync-all` that loaded a claim, ran CI for
/// minutes and saved its CI facts never *decided* anything about the claim,
/// yet writing the whole record back erased a `forgectl claim` made while it
/// ran, and the Stop hook then read live work as free. So for these two
/// fields alone: ours if we changed them against what we read — a claim we
/// took, a release we made — and theirs otherwise. A release we made still
/// stands (`None` differs from the `Some` we read), and a claim another
/// process renewed while we were busy survives our save.
fn with_their_lease(base: Option<&Value>, mine: &Value, theirs: Option<&Value>) -> Value {
    let (Some(mine_o), Some(theirs_o)) = (mine.as_object(), object(theirs)) else {
        return mine.clone();
    };
    let empty = Map::new();
    let base_o = object(base).unwrap_or(&empty);
    let mut out = mine_o.clone();
    for field in LEASE_FIELDS {
        if mine_o.get(field) == base_o.get(field) {
            match theirs_o.get(field) {
                Some(value) => {
                    out.insert(field.to_string(), value.clone());
                }
                None => {
                    out.remove(field);
                }
            }
        }
    }
    Value::Object(out)
}

/// Ours if we changed it, theirs otherwise. Last writer wins on a genuine
/// conflict, which for a single indivisible value is the only answer available.
fn merge_whole(
    base: Option<&Value>,
    mine: Option<&Value>,
    theirs: Option<&Value>,
) -> Option<Value> {
    if mine == base {
        theirs.cloned()
    } else {
        mine.cloned()
    }
}

/// Theirs, with the records we appended appended again.
///
/// `select_history` is written by `record_select`, which pushes onto the end
/// and drains from the front once it is over twenty. So our copy is the one we
/// loaded, minus a prefix, plus a suffix — and the suffix is everything after
/// the last record we read. Splicing that onto their copy keeps both
/// processes' selections, which whole-value last-writer-wins would not: two
/// agents selecting at the same moment is the *expected* case, not a race.
///
/// Length is left to `record_select`, which re-applies its own cap on the next
/// selection. The merge can only ever push it over by the number of records
/// another process added while we held the file.
fn merge_log(base: Option<&Value>, mine: Option<&Value>, theirs: Option<&Value>) -> Option<Value> {
    let (Some(mine_a), Some(theirs_a)) = (array(mine), array(theirs)) else {
        return merge_whole(base, mine, theirs);
    };
    let empty: Vec<Value> = Vec::new();
    let base_a = array(base).unwrap_or(&empty);
    if mine_a == base_a {
        return theirs.cloned();
    }
    let appended: &[Value] = match base_a.last() {
        // We loaded an empty log, so all of ours is new.
        None => mine_a,
        Some(last) => match mine_a.iter().rposition(|record| record == last) {
            Some(at) => &mine_a[at + 1..],
            // The last record we read is not in our log any more, so this was
            // not an append — it was a replacement, and there is no suffix to
            // splice. Ours stands.
            None => return mine.cloned(),
        },
    };
    let mut merged = theirs_a.clone();
    merged.extend(appended.iter().cloned());
    Some(Value::Array(merged))
}

/// Two copies of the merge queue, ticket by ticket.
///
/// A ticket we did not touch is as they have it, gone included. One we added or entered again is ours. One we took
/// out stays out. The order is theirs, with the tickets they do not have at the end, so a ticket that was saved
/// first keeps its place. When both hold the same tickets the order is ours: [`publish`] reads back with the disk's
/// copy as "mine", and an order alone must never make it write again.
///
/// A ticket they took out while we only composed it again stays out. It landed or left the line, and our composition
/// asks for nothing.
fn merge_line(base: Option<&Value>, mine: Option<&Value>, theirs: Option<&Value>) -> Option<Value> {
    let (Some(mine_a), Some(theirs_a)) = (array(mine), array(theirs)) else {
        return merge_whole(base, mine, theirs);
    };
    let empty: Vec<Value> = Vec::new();
    let base_a = array(base).unwrap_or(&empty);
    if mine_a == base_a {
        return theirs.cloned();
    }
    let ticket = |entry: &Value| entry.get("feature_id").cloned();
    let find = |line: &[Value], id: &Option<Value>| -> Option<Value> {
        line.iter().find(|entry| ticket(entry) == *id).cloned()
    };
    let entered = |entry: &Value| {
        (
            entry.get("branch_sha").cloned(),
            entry.get("enqueued_at").cloned(),
        )
    };
    let chosen = |id: &Option<Value>| -> Option<Value> {
        let (b, m, t) = (find(base_a, id), find(mine_a, id), find(theirs_a, id));
        match (&b, &m) {
            _ if b == m => t,
            (Some(read), Some(now)) if t.is_none() && entered(read) == entered(now) => None,
            _ => m,
        }
    };
    let mut ids: Vec<Option<Value>> = Vec::new();
    for entry in theirs_a.iter().chain(mine_a) {
        let id = ticket(entry);
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids.retain(|id| chosen(id).is_some());
    let ours: Vec<Option<Value>> = mine_a.iter().map(ticket).collect();
    if ours.len() == ids.len() && ids.iter().all(|id| ours.contains(id)) {
        ids = ours;
    }
    Some(Value::Array(ids.iter().filter_map(chosen).collect()))
}

fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(|value| value.as_object())
}

fn array(value: Option<&Value>) -> Option<&Vec<Value>> {
    value.and_then(|value| value.as_array())
}
