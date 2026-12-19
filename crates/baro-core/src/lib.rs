//! Core domain types, ring-buffer history, workload grouping, and lens evaluation for `baro`.
#![forbid(unsafe_code)]

pub mod collector;
pub mod comparison;
pub mod history;
pub mod hosts;
pub mod lens;
pub mod network;
pub mod presentation;
pub mod profiles;
pub mod protocol;
pub mod settings;
pub mod sim;
pub mod theme;
pub mod types;
pub mod workloads;
