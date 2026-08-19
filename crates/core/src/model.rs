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

impl std::fmt::Display for FeatureKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            FeatureKind::Feature => "feature",
            FeatureKind::DevScout => "dev-scout",
            FeatureKind::Chore => "chore",
        };
        write!(f, "{}", s)
    }
}

impl std::str::FromStr for FeatureKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "feature" => Ok(FeatureKind::Feature),
            "dev-scout" => Ok(FeatureKind::DevScout),
            "chore" => Ok(FeatureKind::Chore),
            _ => Err(format!("unknown kind: {}", s)),
        }
    }
}
