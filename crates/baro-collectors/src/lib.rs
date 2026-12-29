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
use baro_core::diagnostics::MetricDiagnosis;
#[cfg(target_os = "linux")]
use baro_core::diagnostics::{MetricDiagnosticStatus, MetricId, redact_diagnostic_text};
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

/// Refines missing-metric diagnoses with read-only OS counter probes (Linux `/proc/pressure`
/// and RAPL `/sys/class/powercap`) to distinguish absent sensors from unreadable permissions.
pub fn refine_platform_metrics(metrics: &mut [MetricDiagnosis]) {
    #[cfg(target_os = "linux")]
    {
        for m in metrics
            .iter_mut()
            .filter(|m| m.status != MetricDiagnosticStatus::Available)
        {
            let probe = match m.metric {
                MetricId::CpuPressure => linux_probe(&["/proc/pressure/cpu"]),
                MetricId::IrqPressure => linux_probe(&["/proc/pressure/irq"]),
                MetricId::MemoryPressure => linux_probe(&["/proc/pressure/memory"]),
                MetricId::StoragePressure => linux_probe(&["/proc/pressure/io"]),
                MetricId::CpuPower => linux_probe(&[
                    "/sys/class/powercap/intel-rapl:0/energy_uj",
                    "/sys/class/powercap/intel-rapl/intel-rapl:0/energy_uj",
                ]),
                _ => continue,
            };
            let (status, detail) = match probe {
                ProbeOutcome::Missing => (
                    MetricDiagnosticStatus::UnsupportedSensor,
                    "This host does not expose the counter",
                ),
                ProbeOutcome::Unreadable => (
                    MetricDiagnosticStatus::InsufficientPermissions,
                    "The counter exists but the daemon cannot read it",
                ),
                ProbeOutcome::Readable => continue,
            };
            m.status = status;
            m.detail = redact_diagnostic_text(detail);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = metrics;
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeOutcome {
    Missing,
    Unreadable,
    Readable,
}

#[cfg(target_os = "linux")]
fn linux_probe(paths: &[&str]) -> ProbeOutcome {
    let mut outcome = ProbeOutcome::Missing;
    for path in paths {
        if std::fs::metadata(path).is_err() {
            continue;
        }
        match std::fs::File::open(path) {
            Ok(_) => return ProbeOutcome::Readable,
            Err(_) => outcome = ProbeOutcome::Unreadable,
        }
    }
    outcome
}
