// ns/nest — the native recursive-containment prototype (a scout, not the mechanism).
//
// Canonical docs:
//   - docs/technical/fastenv-nesting.md ("Mandatory contract: authority can only narrow",
//     "Revocation is an observed transaction", the three-level prototype paragraph)
//   - crates/fastenv/docs/prd.md ("native nesting cannot amplify authority", RL-1..RL-9, I-5)
//   - crates/fastenv/docs/scout/native-containment-findings.md (what ran, what did not)
//
// Plan: fastenv-native-containment-prototype
// Intent: show, or refuse to claim, three nested scopes with descendant PID containment, ancestry
//         resource bounds, parent-owned lifetime and a parent policy that is pinned and enforced
//         outside the child, under the existing setup-only host grant.
// Approach: Candidate A of the nesting paper with no resident capability. Each nesting-enabled scope
//           runs a cap-less *spawner*, forked by the scope's PID 1 before the payload, beside the
//           payload and outside its seccomp and Landlock. The host holds one socket per scope. A
//           spawn order arrives on it with the child's status, barrier, cgroup and order descriptors.
//           The spawner re-checks the order against the `ParentAuthority` it pinned when its own
//           scope was built (`authority`), then forks a setup child that runs the same fastenv-ns
//           setup as the top level, from inside the parent's PID, mount and user namespaces. The
//           spawner never holds a capability; the setup child holds only those of the user
//           namespace it creates, and drops them before the payload execs, so RL-2 is unchanged.
//             authority  pinned parent policy, approvals, and the launcher's independent check
//             wire       the order and reply messages with SCM_RIGHTS descriptors
//             spawner    the order loop inside a scope
//             tree       the host's scope registry: serialized activation, closure, journal, recovery
//             cgroups    the aggregate-and-leaf cgroup layout, with recursive observation
// Status: the authority, wire, tree and cgroup logic run at fixture tier with real syscalls
//         (`tests/native_containment.rs`). The namespace code in `ns/mod.rs` (`NsLaunch`) and the
//         three-level run on a grant host (`grant_host_nest_*`) have not executed anywhere: this
//         sandbox has no host grant. No grant-tier claim is made and `NATIVE_CONTAINMENT_PROTOTYPE`
//         stays a proposal. This module adds no host privilege and no persistent capability.

pub mod authority;
pub mod cgroups;
pub mod host;
pub mod runtime;
pub mod spawner;
pub mod tighten;
pub mod tree;
pub mod wire;

pub use authority::{
    admit, child_policy, effective_bounds, Access, Approval, Bounds, ChildBind, ChildRequest,
    Confined, ConfinedBind, Grant, Identity, Layer, Layers, NestRefusal, Network, ParentAuthority,
    Policy, Restriction,
};
