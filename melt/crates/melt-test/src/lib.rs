//! Testing without doubles (blueprint TEST-P, TEST-C-003, C-018, C-019, C-025).
//!
//! An app is tested against real things: real Postgres in a container, and for external APIs a golden fixture
//! recorded from live traffic. This crate records those fixtures, keeps secrets and personal data out of them,
//! notices when the live API's shape has drifted from what was recorded, refuses fixtures older than 30 days,
//! replays them, and lints test code for the doubles the blueprint forbids.
//!
//! Not built yet: HTTP interception at the transport (waits on the `melt-http` decision) and the scheduled refresh job.

pub mod fixtures;
pub mod lint;
pub mod shape;
pub mod socket;

pub use fixtures::{check_dir, record, Fixture, Problem, Recorded, Replay};
pub use shape::{drift, shape_of, Drift};
