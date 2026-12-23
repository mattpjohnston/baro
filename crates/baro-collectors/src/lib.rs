//! Cross-platform OS telemetry backends for `baro`.

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
mod macos_sys;
mod network;
pub mod parsers;
#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(target_os = "windows")]
mod windows_sys;

use baro_core::collector::{CollectError, Collector};
use baro_core::types::SystemSnapshot;

/// Platform-native [`Collector`] selected at compile time via `#[cfg(target_os = ...)]`.
#[derive(Debug)]
pub struct NativeCollector {
    #[cfg(target_os = "linux")]
    inner: linux::LinuxCollector,
    #[cfg(target_os = "macos")]
    inner: macos::MacosCollector,
    #[cfg(target_os = "windows")]
    inner: windows::WindowsCollector,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<NativeCollector>();
};

impl NativeCollector {
    /// Initializes the native collector for the host OS.
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            inner: linux::LinuxCollector::new(),
            #[cfg(target_os = "macos")]
            inner: macos::MacosCollector::new(),
            #[cfg(target_os = "windows")]
            inner: windows::WindowsCollector::new(),
        }
    }
}

impl Default for NativeCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector for NativeCollector {
    fn needs_priming(&self) -> bool {
        true
    }

    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            self.inner.collect()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            Err(CollectError::Unsupported(String::from(
                "native collector is not implemented for this OS; run with --demo",
            )))
        }
    }
}
