//! A content-addressed compile cache for rustc (`ci-rustc-content-cache`).
//!
//! Cargo decides freshness from mtimes and a path-dependent fingerprint, so a
//! shared target directory serves one checkout's artifacts as another's, and
//! an unshared one rebuilds the whole dependency graph per checkout. This
//! wrapper keys a crate's compile output by *what rustc actually reads* —
//! the compiler version, the normalised arguments, the content of every
//! input file rustc itself lists in its dep-info, the environment variables
//! the compilation used, and the content of every upstream artifact it links
//! against — so a store shared by every checkout and run is correct by
//! construction: nothing in a key is a modification time, and a change
//! anywhere upstream changes the key.
//!
//! Only library outputs are cached (rlib, rmeta, dep-info, proc-macro
//! shared objects). Executables, test harnesses, build scripts and anything
//! this crate cannot enumerate the inputs of are passed straight through,
//! with the reason counted. Every failure mode is a passthrough, never a
//! wrong answer.

pub mod args;
pub mod depinfo;
pub mod evict;
pub mod host;
pub mod key;
pub mod run;
pub mod stats;
pub mod store;
