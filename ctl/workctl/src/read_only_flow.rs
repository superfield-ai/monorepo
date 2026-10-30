//! Read-only flows in workctl.
//!
//! A flow that declares `worktree: read-only` runs its prompt steps in a
//! sandbox whose worktree mount is read-only, under a vendor of its own. This
//! module finds those flows and picks out the read-only wrapper of each vendor.
//! It decides nothing about what a step replied: a reply is the flow's output,
//! like any other flow's.

use forge_core::Database;

/// Whether the registered flow declares `worktree: read-only`.
///
/// Read from the flow's registered source, which the plan store holds and no
/// sandbox can reach. A flow with no source, or one that does not parse, is not
/// a read-only flow: it could not have been registered by the parser that
/// reads `worktree:`.
pub fn flow_is_read_only(db: &Database, flow_id: &str) -> bool {
    let Some(flow) = db.flow_get(flow_id) else {
        return false;
    };
    if flow.raw_yaml.trim().is_empty() {
        return false;
    }
    forge_flow::parse_flow_yaml_named(&flow.raw_yaml, flow_id)
        .map(|parsed| parsed.worktree == forge_flow::WorktreeAccess::ReadOnly)
        .unwrap_or(false)
}

/// The `@skill:<id>` flows a flow's prompts name.
fn skill_ids(text: &str) -> Vec<String> {
    const PREFIX: &str = "@skill:";
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find(PREFIX) {
        let after = &rest[pos + PREFIX.len()..];
        let end = after
            .find(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(after.len());
        if end > 0 {
            ids.push(after[..end].to_string());
        }
        rest = &after[end..];
    }
    ids
}

/// Every read-only flow a run of `root_flow` can reach: the flow itself, and
/// each flow its prompts nest with `@skill:`, however deep. In first-seen order.
pub fn read_only_flows(db: &Database, root_flow: &str) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut queue = vec![root_flow.to_string()];
    while let Some(id) = queue.pop() {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id.clone());
        if let Some(flow) = db.flow_get(&id) {
            for step in &flow.steps {
                queue.extend(skill_ids(&step.prompt));
            }
        }
    }
    seen.retain(|id| flow_is_read_only(db, id));
    seen
}

/// The sandboxes of a run, as one read-only flow's steps see them: each
/// vendor's *read-only* wrapper under the vendor's own name. A vendor with no
/// read-only wrapper is absent, so the step is refused by name, never run under
/// the author's writable one.
pub fn read_only_view(
    sandboxes: Option<&crate::vendor_policy::VendorSandboxes>,
) -> crate::vendor_policy::VendorSandboxes {
    let mut view = crate::vendor_policy::VendorSandboxes::new();
    for (key, argv) in sandboxes.into_iter().flatten() {
        if let Some(vendor) = key.strip_suffix(crate::vendor_policy::READ_ONLY_SANDBOX_SUFFIX) {
            view.insert(vendor.to_string(), argv.clone());
        }
    }
    view
}

#[cfg(test)]
mod tests {
    include!("tests/read_only_flow.rs");
}
