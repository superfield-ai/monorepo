//! forge-core: shared types and utilities for the forge/ctl ecosystem.
//!
//! This crate provides core types like Feature, Plan, and other shared
//! data structures used across the ctl workspace.

pub mod batch;
pub mod batches;
pub mod capacity;
pub mod config;
pub mod daemon;
pub mod evidence;
pub mod feature;
pub mod git;
pub mod graph;
pub mod merge_queue;
pub mod plan;
pub mod registry;
pub mod repo;
pub mod selection;
pub mod worktree;
