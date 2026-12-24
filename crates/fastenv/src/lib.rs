// lib.rs — Library entry point for fastenv.
//
// Exposes internal modules for benchmarks and integration tests.
// The binary entry point is src/main.rs.
//
// Canonical docs:
//   - docs/prd.md
//   - crates/fastenv/docs/architecture.md

// The feature `redesign-pending` (off by default) holds the 26 command-line-only modules marked
// below and `parity_check` in main.rs: the fork, exec, diff and du mechanisms the PRD calls
// redesign-pending, the version 0 socket that serves them (service::v0), and the command-line verbs
// that reach them. Its consumer is the service seam of Stage 4 item 2, milestone M6
// (docs/engineering-strategy.md section 8, "Orphan code decisions"). `manifest` and its static gate
// (`manifest_lint`) stay in the default build, because the fast gate runs `fastenv lint-manifest`.
// The default build, and every crate that links fastenv, compiles none of these modules
// (crates/fastenv/docs/architecture.md, "The redesign-pending feature").
pub mod activation;
pub mod attest_wire;
pub mod backend;
#[cfg(feature = "redesign-pending")]
pub mod bench;
#[cfg(feature = "redesign-pending")]
pub mod boundary;
#[cfg(feature = "redesign-pending")]
pub mod build_base;
// ci_executor / ci_gate / ci_import — CI job-manifest decoupling seams
// (dev-scout stubs, issue #821; canonical docs/adr-ci-execution-manifest.md).
// Each is a compile-safe, no-op boundary owning a DISJOINT file so the three
// downstream features land in parallel against the stable `manifest` schema:
//   ci_executor — run the job graph (real impl #822)
//   ci_import   — round-trip GHA YAML <-> manifest (real impl #823)
//   ci_gate     — enforce the four invariants + ci-taxonomy (real impl #824)
#[cfg(feature = "redesign-pending")]
pub mod ci_executor;
#[cfg(feature = "redesign-pending")]
pub mod ci_gate;
#[cfg(feature = "redesign-pending")]
pub mod ci_import;
pub mod conformance;
#[cfg(feature = "redesign-pending")]
pub mod container_runtime;
// deployment — deployment-tier runtime seam (dev-scout stub, issue #663).
// Compile-safe, no-op supervisor for long-lived workloads; real impl is #662.
#[cfg(feature = "redesign-pending")]
pub mod deployment;
#[cfg(feature = "redesign-pending")]
pub mod diff;
#[cfg(feature = "redesign-pending")]
pub mod discard;
// docker — the optional Docker backend (feature `docker`, off by default; service-seam.md, "Docker backend, as implemented").
#[cfg(feature = "docker")]
pub mod docker;
#[cfg(feature = "redesign-pending")]
pub mod doctor;
#[cfg(feature = "redesign-pending")]
pub mod du;
#[cfg(feature = "redesign-pending")]
pub mod e2e_smoke;
#[cfg(feature = "redesign-pending")]
pub mod exec;
#[cfg(feature = "redesign-pending")]
pub mod export_patch;
#[cfg(feature = "redesign-pending")]
pub mod fork;
#[cfg(feature = "redesign-pending")]
pub mod gc;
// grant — the fastenv host grant: probe and refusals (redesign-architecture.md section 3).
pub mod grant;
#[cfg(feature = "redesign-pending")]
pub mod guest_ebpf;
#[cfg(feature = "redesign-pending")]
pub mod guest_harness;
#[cfg(feature = "redesign-pending")]
pub mod host_control_plane;
#[cfg(feature = "redesign-pending")]
pub mod host_ebpf;
// journal — the durable operation journal of the runtime service (service-seam.md, version 1).
pub mod journal;
// launcher — the container launcher moved from melt-runtime, the identity mapping and the prepare
// barrier (service-seam.md, "Launcher moved from Melt, as implemented").
pub mod launcher;
// layer_cache — authorized, bounded, pinned layer expansion (service-seam.md, "Layer cache, as implemented").
pub mod layer_cache;
// manifest — the versioned, substrate-agnostic CI job-manifest schema
// (issue #821). The foundational contract the three seams above consume.
pub mod manifest;
// manifest_lint — the static gate `fastenv lint-manifest` runs on a CI manifest (moved from ci_gate).
pub mod manifest_lint;
#[cfg(feature = "redesign-pending")]
pub mod mount_path;
// ns — the fastenv-ns launcher: namespaces, mounts, Landlock, seccomp.
pub mod agent_volume_wire;
pub mod agent_wire;
pub mod native_foundation;
pub mod nest_wire;
pub mod ns;
// org_vm — bounded prototype of the optional fastenv-ext-vm org VM profile (fastenv-ext-vm-design).
// Core never calls it (N-8); docs/ext-vm-design.md states what it proves.
pub mod org_vm;
pub mod org_vm_guest;
#[cfg(feature = "redesign-pending")]
pub mod privileged_harness;
pub mod quota;
// vm_snapshot — optional, experimental VM snapshot and resume with deduplicated storage
// (fastenv-vm-snapshot-resume-dedup). Off by default: not compiled without the `vm-snapshot` feature.
#[cfg(feature = "vm-snapshot")]
pub mod vm_snapshot;
// recovery — daemon restart: adopt or kill by proven process identity.
pub mod recovery;
#[cfg(feature = "redesign-pending")]
pub mod registry;
// relay — the bounded TCP relay: setup-time socketpairs with immutable endpoint
// ids that carry a job's queue, database and collector traffic and a declared
// ingress, with destinations and DNS validated on connect, expiry and
// revocation closing live pairs, and every pair and buffer charged
// (service-seam.md, "The bounded TCP relay, as implemented").
pub mod relay;
// protocol_compat — the per-workload protocol inventory, the probes against the relay profile and the
// judge that refuses a TCP reachability result for a QUIC or datagram need (service-seam.md, "Protocol
// compatibility, as implemented").
pub mod protocol_compat;
// registry_source — the live authorized source of the layer cache: the
// `ctl-registry-descriptor-transport` wire protocol and the verified
// enrollment-to-registry grant mapping (service-seam.md, "Layer cache, as
// implemented"). Links no ctl crate.
pub mod node_registry;
// oci_image — the OCI image index, manifest and configuration, as far as fastenv and melt-runtime
// read them. The one place these types live (melt/docs/design/runtime.md).
pub mod oci_image;
pub mod registry_source;
// reservations — the deployment controller lease, its monotonically fenced
// epochs, and atomic worker-type and ancestry-budget replica reservations
// (06-scheduler.md, "One fenced controller"). The version 1 server serves its
// five operations; it keeps no second store of generations or processes.
pub mod reservations;
// rootless_guardrail — the unit suite under the namespace kill filter (RL-3).
mod rootless_guardrail;
// ccsd_store — the one CCSD call: `run-enrolled --out-ccsd` stores a token (service-seam.md).
mod ccsd_store;
// run_cgroup — the per-run cgroup under the delegated subtree (I-7).
pub mod run_cgroup;
#[cfg(feature = "redesign-pending")]
pub mod security_regression;
// socket_grant — job-scoped signed tokens for the service socket (09-security.md).
pub mod socket_grant;
pub mod tighten_planes;
// service — the service seam Platform calls (docs/service-seam.md).
pub mod service;
// telemetry — one OTLP span per job step (job contract, "Trace context").
pub mod telemetry;
// runtime_telemetry — attributed, bounded runtime signals to an explicitly granted collector
// (service-seam.md, "Runtime telemetry, as implemented").
pub mod runtime_telemetry;
// watchdog — the independent domain watchdog: one rootless, locked,
// epoch-fenced supervisor process per trust domain that holds every timed job's
// wall-clock deadline in durable enrollment records pinned to the journal's
// process identity, so a crash of the request-serving daemon cannot disable a
// deadline (service-seam.md, "The independent domain watchdog, as implemented").
pub mod watchdog;
// watcher_token — the operator issues CCSD's lifecycle watcher its socket grant token.
pub mod watcher_token;
// fd_headroom — the open-file limit of `fastenv serve`: the start-up raise of the soft limit to the
// hard limit, and the headroom check `prepare` makes before it creates a job's descriptors
// (redesign-architecture.md, "The open-file limit of fastenv serve").
pub mod fd_headroom;
// wire_server — the version 1 lifecycle server: capabilities, create, prepare,
// activate, status, operation, stop and remove over the real unix socket, behind
// the socket grant, on the journal, the admission ledger and the launcher
// barrier (service-seam.md, "The version 1 lifecycle server, as implemented").
pub mod wire_serve;
pub mod wire_server;
// throwaway — a rootless version 1 server a test starts on a private socket and root, and tears down
// on drop (service-seam.md, "A throwaway server for tests").
pub mod throwaway;
pub mod wire_streams;

// parity_check is declared in main.rs only because it references crate::Cli.
// It cannot be part of the library crate without moving the Cli struct here.
// See src/parity_check.rs for the Phase 6 parity table.

// Hero Pass synthesis proposals (see docs/prototypes/hero-pass/coverage.md). Inert type seams only:
// none is registered with the service, the journal, or any backend. Not a stable API.
pub mod containment;
#[cfg(feature = "redesign-pending")]
pub mod efficiency;
pub mod foundation;
// Hero Pass scaffold of the forge plan (docs/prototypes/forge-hero-pass/README.md): CI parity, build cache
// mounts and step read sets, each behind a named refusal. Registered with nothing.
pub mod forge_ci;
pub mod lifecycle;
pub mod log_pipeline;
pub mod network;
pub mod placement;
pub mod sender_binding;
