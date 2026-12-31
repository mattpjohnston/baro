//! Core domain types, ring-buffer history, workload grouping, and lens evaluation for `baro`.
#![forbid(unsafe_code)]

pub mod automation;
pub mod backup;
pub mod collector;
pub mod comparison;
pub mod diagnostics;
pub mod explain;
pub mod fleet;
pub mod handoff;
pub mod history;
pub mod hosts;
pub mod lens;
pub mod markers;
pub mod mcp;
pub mod network;
pub mod pairing;
pub mod preferences;
pub mod presentation;
pub mod profiles;
pub mod protocol;
pub mod report;
mod report_redact;
pub mod settings;
pub mod sim;
pub mod sizing;
pub mod theme;
pub mod types;
pub mod workloads;
