//! Core domain types, ring-buffer history, workload grouping, and lens evaluation for `baro`.
#![forbid(unsafe_code)]

pub mod collector;
pub mod history;
pub mod hosts;
pub mod lens;
pub mod markers;
pub mod protocol;
pub mod report;
mod report_redact;
pub mod sim;
pub mod theme;
pub mod types;
pub mod workloads;
