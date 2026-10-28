//! Image tag hold seam. Proposal only: no hold is taken or released, and `images::prune_superseded` and its
//! two callers (`lib.rs` after a build, `ctl/src/fragments/ci_capacity_cli.rs`) are unchanged.

use std::collections::BTreeSet;

// Plan: ctl-sandbox-build-prunes-live-run-tags
// Intent: a sandbox image build never removes a forge-sandbox tag that another live run or worker has
//         resolved and not released; superseded tags are still pruned once nobody holds them; a run whose
//         tag is missing at container start records an infrastructure failure naming the tag.
// Approach: a hold per resolved tag (a lease file or plan-store row) released at run end; prune keeps the
//           tag just built plus every held tag. When the holds cannot be read, prune keeps everything, so
//           an unreadable hold store fails toward retention, never toward deletion.
// Status: proposed scaffold. Nothing implements `TagHolds`, and the build path still prunes every tag but
//         the one just built. The workaround in the feature's handoff still applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldTags {
    Known(BTreeSet<String>),
    Unknown(String),
}
pub trait TagHolds {
    type Hold;
    type Error;
    fn hold(&self, tag: &str, holder: &str) -> Result<Self::Hold, Self::Error>;
    fn release(&self, hold: Self::Hold) -> Result<(), Self::Error>;
    fn held(&self) -> HeldTags;
}
/// The `keep` list a hold-aware prune would pass, or `None` to prune nothing.
pub fn keep_with_holds(just_built: &str, held: &HeldTags) -> Option<Vec<String>> {
    match held {
        HeldTags::Unknown(_) => None,
        HeldTags::Known(tags) => {
            let mut keep: BTreeSet<String> = tags.clone();
            keep.insert(just_built.to_string());
            Some(keep.into_iter().collect())
        }
    }
}
/// A run's image tag was gone at container start. An infrastructure failure, never a test failure; the
/// class vocabulary is ci-infrastructure-failure-classes-and-per-check-outcomes' `InfrastructureClass`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingImageTag {
    pub tag: String,
}
