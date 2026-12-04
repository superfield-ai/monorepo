//! Testing without doubles (blueprint TEST-P, TEST-C-003, C-018, C-019, C-025).
//!
//! An app is tested against real things: real Postgres in a container, and for external APIs a golden fixture
//! recorded from live traffic. This crate records those fixtures, keeps secrets and personal data out of them,
//! notices when the live API's shape has drifted from what was recorded, refuses fixtures older than 30 days,
//! replays them, and lints test code for the doubles the blueprint forbids.
//!
//! `webauthn` is a software passkey authenticator. It is not a double: it signs with a real key, and the server
//! under test verifies it with the production verifier. Apps use it to test their passkey routes over HTTP.
//!
//! `password` holds the helpers for the password path (`melt_auth::password`): random passwords, request bodies, a rotated
//! test administrator stored without CCSD (feature `password-admin`, tests only), and a
//! scan that fails a test when a password's plaintext, hex, or base64 form is in a store, a log, or an error.
//!
//! `model` is a model-service double: a local melt-http server that speaks the Messages and Message Batches wire,
//! records every request byte for byte, serves recorded batch results, binds a chosen address, and answers
//! unscripted batch items with a default result. Apps test their melt-inference client
//! against it over real HTTP.
//!
//! `ccsd` (feature `ccsd-broker`, tests only) puts a real CCSD Postgres broker in front of testpg: `BrokeredPg` returns
//! the settings `melt-pg` reads in its default mode, and never the password (`docs/design/pg.md`, Testing through the
//! broker). `AdminHashRelease` holds an app's first administrator password in a real CCSD and grants its Argon2id hash
//! release, so a test drives `Passwords::bootstrap_admin` with no ccsd-core dependency (ccsd ADR 0012). Its hash is
//! Argon2id at 64 MiB and 3 passes, which an unoptimized debug build cannot derive inside a startup's 10 s read on a
//! busy host: an app that uses it adds `[profile.dev.package.argon2]` and `[profile.dev.package.blake2]` with
//! `opt-level = 3` to its workspace `Cargo.toml` (see `AdminHashRelease`).
//!
//! `live` is the live recording driver behind `melt fixtures record`: one named request to a real endpoint, with the
//! credential read from a file the operator names, written through `record`. Only an operator runs it.
//!
//! Not built yet: HTTP interception at the transport (waits on the `melt-http` decision) and the scheduled refresh job.

#[cfg(feature = "ccsd-broker")]
pub mod ccsd;
pub mod fixtures;
pub mod lint;
pub mod live;
pub mod model;
pub mod password;
pub mod shape;
pub mod socket;
pub mod webauthn;

pub use fixtures::{check_dir, record, Fixture, Problem, Recorded, Replay};
pub use shape::{drift, shape_of, Drift};
