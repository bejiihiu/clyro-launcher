//! Real end-to-end scenarios over the production launcher crates.
//!
//! This crate is test-only (`publish = false`). It owns one loopback HTTP fixture and a
//! harness that assembles the real database, storage, CAS, download manager, metadata
//! clients, install engine, pack workflows and launch planner. Nothing here replaces a
//! launcher implementation: the only stand-ins are the external boundary (an HTTP/1.1
//! origin on `127.0.0.1`) and a fake Java executable path that is never spawned.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod env;
pub mod fixture;
pub mod fixtures;
pub mod packs;
