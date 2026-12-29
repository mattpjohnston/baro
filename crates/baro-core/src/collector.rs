use std::fmt;

use crate::diagnostics::{MetricDiagnosticStatus, MetricId};
use crate::types::{HostId, SystemSnapshot};

/// Failure returned by a platform telemetry collector or peer stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollectError {
    /// Failed reading a kernel, OS, or transport source.
    Io(String),
    /// Malformed or unexpected data format.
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

    /// Whether the very first `collect()` call only primes OS delta counters (CPU/disk/net)
    /// and should be discarded before retaining baseline telemetry.
    fn needs_priming(&self) -> bool {
        false
    }

    /// Optional per-metric diagnostic hints observed directly by this collector backend
    /// (for example, Windows `PresentMon` state, macOS energy sensor availability, or Linux
    /// counter permission outcomes).
    fn diagnostic_hints(&self) -> Vec<(MetricId, MetricDiagnosticStatus, String)> {
        Vec::new()
    }
}

/// Uniform peer/local host telemetry source enabling local and remote hosts to share one UI path.
pub trait HostSource {
    /// Stable host identifier.
    fn host_id(&self) -> &HostId;

    /// Fetches the latest snapshot for this host.
    ///
    /// # Errors
    /// Returns [`CollectError`] if polling or transport fails.
    fn poll(&mut self) -> Result<SystemSnapshot, CollectError>;
}

/// Adapts any local [`Collector`] into a [`HostSource`].
#[derive(Debug)]
pub struct LocalHostSource<C> {
    host_id: HostId,
    collector: C,
}

impl<C: Collector> LocalHostSource<C> {
    /// Wraps a collector under a known [`HostId`].
    #[must_use]
    pub const fn new(host_id: HostId, collector: C) -> Self {
        Self { host_id, collector }
    }
}

impl<C: Collector> HostSource for LocalHostSource<C> {
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    fn poll(&mut self) -> Result<SystemSnapshot, CollectError> {
        let snap = self.collector.collect()?;
        self.host_id = snap.host.id.clone();
        Ok(snap)
    }
}
