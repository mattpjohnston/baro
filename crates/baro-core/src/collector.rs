use std::fmt;

use crate::types::SystemSnapshot;

/// Failure returned by a platform telemetry collector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollectError {
    /// Failed reading a kernel or OS source.
    Io(String),
    /// Malformed or unexpected kernel data format.
    Parse(String),
    /// Platform backend is not implemented on this OS target.
    Unsupported(String),
}

impl fmt::Display for CollectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "collector I/O error: {msg}"),
            Self::Parse(msg) => write!(f, "collector parse error: {msg}"),
            Self::Unsupported(msg) => write!(f, "collector unsupported: {msg}"),
        }
    }
}

impl std::error::Error for CollectError {}

/// Synchronous host telemetry source implemented by OS collectors and simulators.
pub trait Collector {
    /// Captures one normalized [`SystemSnapshot`].
    ///
    /// # Errors
    /// Returns [`CollectError`] if reading or parsing core OS counters fails.
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError>;
}
