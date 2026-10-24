use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FeatureStatus {
    Proposed,
    Specced,
    InProgress,
    Coded,
    Qa,
    Wontfix,
    Merged,
}

impl FeatureStatus {
    pub fn is_done(self) -> bool {
        matches!(self, FeatureStatus::Merged | FeatureStatus::Wontfix)
    }

    pub fn ordinal(self) -> u8 {
        match self {
            FeatureStatus::Proposed => 0,
            FeatureStatus::Specced => 1,
            FeatureStatus::InProgress => 2,
            FeatureStatus::Coded => 3,
            FeatureStatus::Qa => 4,
            FeatureStatus::Wontfix => 5,
            FeatureStatus::Merged => 6,
        }
    }
}

impl std::fmt::Display for FeatureStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            FeatureStatus::Proposed => "proposed",
            FeatureStatus::Specced => "specced",
            FeatureStatus::Wontfix => "wontfix",
            FeatureStatus::InProgress => "in-progress",
            FeatureStatus::Coded => "coded",
            FeatureStatus::Qa => "qa",
            FeatureStatus::Merged => "merged",
        };
        write!(f, "{}", s)
    }
}

impl std::str::FromStr for FeatureStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "proposed" => Ok(FeatureStatus::Proposed),
            "specced" => Ok(FeatureStatus::Specced),
            "wontfix" => Ok(FeatureStatus::Wontfix),
            "in-progress" => Ok(FeatureStatus::InProgress),
            "coded" => Ok(FeatureStatus::Coded),
            "qa" => Ok(FeatureStatus::Qa),
            "merged" => Ok(FeatureStatus::Merged),
            _ => Err(format!("unknown status: {}", s)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateVerdict {
    Pass,
    Advisory,
    Fail,
    Blocker,
    None,
}

impl GateVerdict {
    pub fn is_acceptable(self) -> bool {
        matches!(self, GateVerdict::Pass | GateVerdict::Advisory)
    }
}

impl std::fmt::Display for GateVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            GateVerdict::Pass => "pass",
            GateVerdict::Advisory => "advisory",
            GateVerdict::Fail => "fail",
            GateVerdict::Blocker => "blocker",
            GateVerdict::None => "none",
        };
        write!(f, "{}", s)
    }
}

impl std::str::FromStr for GateVerdict {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pass" => Ok(GateVerdict::Pass),
            "advisory" => Ok(GateVerdict::Advisory),
            "fail" => Ok(GateVerdict::Fail),
            "blocker" => Ok(GateVerdict::Blocker),
            "none" => Ok(GateVerdict::None),
            _ => Err(format!("unknown verdict: {}", s)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeatureKind {
    Feature,
    DevScout,
    Chore,
}

impl FeatureKind {
    /// Every kind, in the order a reader should be shown them. Whatever names
    /// the valid kinds — the CLI's `--help`, a parse rejection, the shell's
    /// help listing — reads this array, so a set of values advertised in one
    /// place and forgotten in another is not expressible.
    pub const ALL: [FeatureKind; 3] = [
        FeatureKind::Feature,
        FeatureKind::DevScout,
        FeatureKind::Chore,
    ];

    /// The spelling the CLI accepts and prints. Both `Display` and `FromStr`
    /// go through here, so the set of strings that parse and the set that get
    /// printed are the same strings rather than two copies of one list.
    ///
    /// Taken by value, like the CLI's own `Capability::as_str`: the kind is
    /// `Copy`, so a reference to it buys the caller nothing.
    pub const fn as_str(self) -> &'static str {
        match self {
            FeatureKind::Feature => "feature",
            FeatureKind::DevScout => "dev-scout",
            FeatureKind::Chore => "chore",
        }
    }

    /// The accepted spellings joined for a message — a rejection, a usage
    /// line. Derived from `ALL` so it cannot name a different set than
    /// `from_str` accepts.
    pub fn value_list(separator: &str) -> String {
        FeatureKind::ALL.map(|kind| kind.as_str()).join(separator)
    }
}

impl std::fmt::Display for FeatureKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl std::str::FromStr for FeatureKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Searching `ALL` rather than matching literals keeps the accepted
        // values and the advertised ones provably identical, and lets the
        // rejection name them: an operator who typed `--kind bug` learns what
        // to type instead from the error itself.
        FeatureKind::ALL
            .into_iter()
            .find(|kind| kind.as_str() == s)
            .ok_or_else(|| {
                format!(
                    "unknown kind: {} (valid values: {})",
                    s,
                    FeatureKind::value_list(", ")
                )
            })
    }
}

/// Whether a checklist group's items may be completed in any order, or must
/// be completed strictly in list order.
///
/// `Copy` and small, like `FeatureKind`, and the same `as_str`/`FromStr` split
/// for the same reason: the plan file stores the spelling a human typed
/// (`ordered`/`unordered`), not this enum's Rust variant name — see
/// `crate::plan::schema::ChecklistGroupFile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChecklistOrdering {
    /// Items are completed in list order: an item may not be completed while
    /// an earlier item in the same group is still pending.
    Ordered,
    /// Items may be completed independently, in any order.
    Unordered,
}

impl ChecklistOrdering {
    pub const ALL: [ChecklistOrdering; 2] =
        [ChecklistOrdering::Ordered, ChecklistOrdering::Unordered];

    pub const fn as_str(self) -> &'static str {
        match self {
            ChecklistOrdering::Ordered => "ordered",
            ChecklistOrdering::Unordered => "unordered",
        }
    }

    pub fn value_list(separator: &str) -> String {
        ChecklistOrdering::ALL
            .map(|ordering| ordering.as_str())
            .join(separator)
    }
}

impl std::fmt::Display for ChecklistOrdering {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl std::str::FromStr for ChecklistOrdering {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ChecklistOrdering::ALL
            .into_iter()
            .find(|ordering| ordering.as_str() == s)
            .ok_or_else(|| {
                format!(
                    "unknown checklist ordering: {} (valid values: {})",
                    s,
                    ChecklistOrdering::value_list(", ")
                )
            })
    }
}

/// Whether one checklist item is still open or has been completed.
///
/// Deliberately two states, not three: an item is either pending or
/// completed, and `reopen-checklist-item` is what moves it back — there is no
/// separate "in progress" because nothing in the checklist model tracks
/// partial work on a single item, only which items are done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChecklistItemState {
    Pending,
    Completed,
}

impl ChecklistItemState {
    pub const ALL: [ChecklistItemState; 2] =
        [ChecklistItemState::Pending, ChecklistItemState::Completed];

    pub const fn as_str(self) -> &'static str {
        match self {
            ChecklistItemState::Pending => "pending",
            ChecklistItemState::Completed => "completed",
        }
    }

    pub fn value_list(separator: &str) -> String {
        ChecklistItemState::ALL
            .map(|state| state.as_str())
            .join(separator)
    }

    pub fn is_complete(self) -> bool {
        matches!(self, ChecklistItemState::Completed)
    }
}

impl std::fmt::Display for ChecklistItemState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl std::str::FromStr for ChecklistItemState {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ChecklistItemState::ALL
            .into_iter()
            .find(|state| state.as_str() == s)
            .ok_or_else(|| {
                format!(
                    "unknown checklist item state: {} (valid values: {})",
                    s,
                    ChecklistItemState::value_list(", ")
                )
            })
    }
}
