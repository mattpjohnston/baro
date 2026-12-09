//! Cross-platform OS telemetry backends for `baro`.

#[cfg(target_os = "linux")]
pub mod linux;
pub mod parsers;

use baro_core::collector::{CollectError, Collector};
use baro_core::types::SystemSnapshot;

/// Platform-native [`Collector`] selected at compile time via `#[cfg(target_os = ...)]`.
#[derive(Debug)]
pub struct NativeCollector {
    #[cfg(target_os = "linux")]
    inner: linux::LinuxCollector,
}

impl NativeCollector {
    /// Initializes the native collector for the host OS.
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            inner: linux::LinuxCollector::new(),
        }
    }
}

impl Default for NativeCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector for NativeCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        #[cfg(target_os = "linux")]
        {
            self.inner.collect()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(CollectError::Unsupported(String::from(
                "native collector for this OS is scheduled for M3/M4; run with --demo",
            )))
        }
    }
}
