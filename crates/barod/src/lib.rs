//! Background collection daemon, Unix/TCP/SSH transport, and multi-host peer manager for `baro`.
#![forbid(unsafe_code)]

pub mod automation;
pub mod backup;
pub mod client;
pub mod diagnostics;
pub mod fleet;
pub mod mcp;
pub mod pairing;
pub mod preferences;
pub mod remote_config;
pub mod rollup_store;
pub mod server;
pub mod service;
pub mod settings;
