//! Cross-platform OS telemetry backends for `baro`.

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
mod linux_cgroup;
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
#[cfg(target_os = "linux")]
use baro_core::diagnostics::redact_diagnostic_text;
use baro_core::diagnostics::{MetricDiagnosis, MetricDiagnosticStatus, MetricId};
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

    fn diagnostic_hints(&self) -> Vec<(MetricId, MetricDiagnosticStatus, String)> {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            self.inner.diagnostic_hints()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            Vec::new()
        }
    }
}

/// Observed state of the Windows `PresentMon` frame-timing provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PresentMonOutcome {
    /// No foreground 3D process is currently being tracked.
    #[default]
    IdleNoTarget,
    /// `PresentMon` is running and attached, and has not emitted a frame sample yet (`NoData`).
    RunningNoData,
    /// Fresh frame samples are arriving.
    ActiveSample,
    /// `PresentMon` could not be started (disabled, missing service, or unavailable).
    Unavailable,
    /// The active `PresentMon` session broke and is awaiting retry.
    SessionBroken,
}

/// Maps an observed Windows `PresentMon` outcome to an honest diagnostic hint.
///
/// Crucially, `RunningNoData` and `IdleNoTarget` are never reported as `DisabledProvider`.
#[must_use]
pub const fn presentmon_diagnostic_hint(
    outcome: PresentMonOutcome,
) -> Option<(MetricDiagnosticStatus, &'static str)> {
    match outcome {
        PresentMonOutcome::ActiveSample => None,
        PresentMonOutcome::IdleNoTarget => Some((
            MetricDiagnosticStatus::UnsupportedSensor,
            "No foreground 3D application is presenting frames right now",
        )),
        PresentMonOutcome::RunningNoData => Some((
            MetricDiagnosticStatus::UnsupportedSensor,
            "PresentMon is running; no frame timing data has arrived yet",
        )),
        PresentMonOutcome::Unavailable => Some((
            MetricDiagnosticStatus::DisabledProvider,
            "The PresentMon frame timing provider is unavailable or turned off",
        )),
        PresentMonOutcome::SessionBroken => Some((
            MetricDiagnosticStatus::StaleCachedData,
            "PresentMon session was interrupted and is reconnecting",
        )),
    }
}

/// Observed state of macOS CPU power sampling (`IOReport` / SMC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MacosPowerOutcome {
    /// No sample collected yet or priming first delta.
    #[default]
    Priming,
    /// Fresh CPU power readings are arriving.
    Available,
    /// Neither `IOReport` nor SMC reported CPU power (not an unconfirmed permission claim).
    Unavailable,
}

/// Maps an observed macOS power backend state to an honest diagnostic hint without fabricating
/// administrator-permission blame when `IOReport`/SMC simply did not report a value.
#[must_use]
pub const fn macos_power_diagnostic_hint(
    outcome: MacosPowerOutcome,
) -> Option<(MetricDiagnosticStatus, &'static str)> {
    match outcome {
        MacosPowerOutcome::Available => None,
        MacosPowerOutcome::Priming => Some((
            MetricDiagnosticStatus::UnsupportedSensor,
            "Energy counters are priming on this Mac",
        )),
        MacosPowerOutcome::Unavailable => Some((
            MetricDiagnosticStatus::UnsupportedSensor,
            "IOReport and SMC did not report CPU power on this Mac",
        )),
    }
}

/// Result of a read-only Linux counter accessibility probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxProbeOutcome {
    Missing,
    PermissionDenied,
    IoError,
    Readable,
}

/// Maps an OS I/O error kind from reading a Linux counter into a diagnostic probe outcome.
#[must_use]
pub const fn classify_io_error_kind(kind: std::io::ErrorKind) -> LinuxProbeOutcome {
    match kind {
        std::io::ErrorKind::NotFound => LinuxProbeOutcome::Missing,
        std::io::ErrorKind::PermissionDenied => LinuxProbeOutcome::PermissionDenied,
        _ => LinuxProbeOutcome::IoError,
    }
}

/// Maps a read-only Linux counter probe result to an honest diagnostic status and detail.
///
/// Notably, a `Readable` counter clears any prior permission diagnosis instead of keeping it.
#[must_use]
pub const fn classify_linux_probe(
    outcome: LinuxProbeOutcome,
) -> (MetricDiagnosticStatus, &'static str) {
    match outcome {
        LinuxProbeOutcome::Missing => (
            MetricDiagnosticStatus::UnsupportedSensor,
            "This host does not expose the counter",
        ),
        LinuxProbeOutcome::PermissionDenied => (
            MetricDiagnosticStatus::InsufficientPermissions,
            "The counter exists but the daemon lacks permission to read it",
        ),
        LinuxProbeOutcome::IoError => (
            MetricDiagnosticStatus::UnsupportedSensor,
            "The counter could not be read due to an OS I/O error",
        ),
        LinuxProbeOutcome::Readable => (
            MetricDiagnosticStatus::UnsupportedSensor,
            "The counter is readable but did not yield a reading yet",
        ),
    }
}

/// Performs a small bounded read on `path` so counters that open cleanly but fail on `read(2)`
/// (e.g., `EIO`, `EACCES`, or `EISDIR`) are classified truthfully rather than treated as readable.
///
/// # Errors
/// Returns the underlying `open(2)` or `read(2)` I/O error.
pub fn probe_file_readable(path: &std::path::Path) -> std::io::Result<()> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(path)?;
    let mut buf = [0_u8; 64];
    loop {
        match file.read(&mut buf) {
            Ok(_) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

/// Evaluates candidate counter paths via an injectable read probe distinguishing
/// `NotFound`, `PermissionDenied`, other I/O errors, and readable counters.
#[must_use]
pub fn probe_paths_with(
    paths: &[&str],
    mut try_read: impl FnMut(&str) -> std::io::Result<()>,
) -> LinuxProbeOutcome {
    let mut outcome = LinuxProbeOutcome::Missing;
    for path in paths {
        match try_read(path) {
            Ok(()) => return LinuxProbeOutcome::Readable,
            Err(err) => match classify_io_error_kind(err.kind()) {
                LinuxProbeOutcome::Missing => {}
                LinuxProbeOutcome::PermissionDenied => {
                    outcome = LinuxProbeOutcome::PermissionDenied;
                }
                LinuxProbeOutcome::IoError => {
                    if outcome != LinuxProbeOutcome::PermissionDenied {
                        outcome = LinuxProbeOutcome::IoError;
                    }
                }
                LinuxProbeOutcome::Readable => return LinuxProbeOutcome::Readable,
            },
        }
    }
    outcome
}

/// Refines missing-metric diagnoses with read-only OS counter probes (Linux `/proc/pressure`
/// and RAPL `/sys/class/powercap`) to distinguish absent sensors, permission denials, I/O errors,
/// and readable-but-silent counters.
pub fn refine_platform_metrics(metrics: &mut [MetricDiagnosis]) {
    #[cfg(target_os = "linux")]
    {
        for m in metrics
            .iter_mut()
            .filter(|m| m.status != MetricDiagnosticStatus::Available)
        {
            let paths: &[&str] = match m.metric {
                MetricId::CpuPressure => &["/proc/pressure/cpu"],
                MetricId::IrqPressure => &["/proc/pressure/irq"],
                MetricId::MemoryPressure => &["/proc/pressure/memory"],
                MetricId::StoragePressure => &["/proc/pressure/io"],
                MetricId::CpuPower => &[
                    "/sys/class/powercap/intel-rapl:0/energy_uj",
                    "/sys/class/powercap/intel-rapl/intel-rapl:0/energy_uj",
                ],
                _ => continue,
            };
            let outcome = probe_paths_with(paths, |p| probe_file_readable(std::path::Path::new(p)));
            let (status, detail) = classify_linux_probe(outcome);
            m.status = status;
            m.detail = redact_diagnostic_text(detail);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = metrics;
}

#[cfg(test)]
mod diagnostics_probe_tests {
    use std::io::{self, ErrorKind};

    use super::*;

    #[test]
    fn windows_presentmon_no_data_is_never_disabled_provider() {
        let (no_data, _) =
            presentmon_diagnostic_hint(PresentMonOutcome::RunningNoData).expect("hint");
        assert_ne!(no_data, MetricDiagnosticStatus::DisabledProvider);
        let (idle, _) = presentmon_diagnostic_hint(PresentMonOutcome::IdleNoTarget).expect("hint");
        assert_ne!(idle, MetricDiagnosticStatus::DisabledProvider);
        let (unavail, unavail_detail) =
            presentmon_diagnostic_hint(PresentMonOutcome::Unavailable).expect("hint");
        assert_eq!(unavail, MetricDiagnosticStatus::DisabledProvider);
        assert!(!unavail_detail.to_ascii_lowercase().contains("reconnect"));
        let (broken, broken_detail) =
            presentmon_diagnostic_hint(PresentMonOutcome::SessionBroken).expect("hint");
        assert_eq!(broken, MetricDiagnosticStatus::StaleCachedData);
        assert!(broken_detail.to_ascii_lowercase().contains("reconnect"));
        assert!(presentmon_diagnostic_hint(PresentMonOutcome::ActiveSample).is_none());
    }

    #[test]
    fn linux_probe_file_readable_catches_read_errors_after_successful_open() {
        // A directory opens cleanly on Linux/Unix, while `read(2)` fails with `EISDIR` (`IoError`),
        // proving `probe_file_readable` actually exercises `read(2)` instead of stopping at `open`.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let tmp = std::env::temp_dir().join(format!("baro-probe-read-test-{nanos}"));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("create test dir");
        let dir_err = probe_file_readable(&tmp).expect_err("reading a directory must fail");
        #[cfg(unix)]
        assert_eq!(
            classify_io_error_kind(dir_err.kind()),
            LinuxProbeOutcome::IoError
        );
        // On Windows, `File::open` on a directory fails with `ERROR_ACCESS_DENIED` before `read`.
        #[cfg(not(unix))]
        assert_eq!(
            classify_io_error_kind(dir_err.kind()),
            LinuxProbeOutcome::PermissionDenied
        );

        let file_path = tmp.join("energy_uj");
        std::fs::write(&file_path, "123456\n").expect("write test counter");
        assert!(probe_file_readable(&file_path).is_ok());

        let missing = tmp.join("missing");
        let miss_err = probe_file_readable(&missing).expect_err("missing counter must fail");
        assert_eq!(
            classify_io_error_kind(miss_err.kind()),
            LinuxProbeOutcome::Missing
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn macos_missing_power_never_fabricates_permission_error() {
        for outcome in [MacosPowerOutcome::Priming, MacosPowerOutcome::Unavailable] {
            let (status, detail) = macos_power_diagnostic_hint(outcome).expect("hint");
            assert_eq!(status, MetricDiagnosticStatus::UnsupportedSensor);
            assert!(!detail.to_ascii_lowercase().contains("administrator"));
        }
        assert!(macos_power_diagnostic_hint(MacosPowerOutcome::Available).is_none());
    }

    #[test]
    fn linux_probe_distinguishes_not_found_permission_denied_io_error_and_readable() {
        let not_found = probe_paths_with(&["/a", "/b"], |_| {
            Err(io::Error::new(ErrorKind::NotFound, "missing"))
        });
        assert_eq!(not_found, LinuxProbeOutcome::Missing);
        assert_eq!(
            classify_linux_probe(not_found).0,
            MetricDiagnosticStatus::UnsupportedSensor
        );

        let denied = probe_paths_with(&["/a", "/b"], |p| {
            if p == "/b" {
                Err(io::Error::new(ErrorKind::PermissionDenied, "eperm"))
            } else {
                Err(io::Error::new(ErrorKind::NotFound, "enoent"))
            }
        });
        assert_eq!(denied, LinuxProbeOutcome::PermissionDenied);
        assert_eq!(
            classify_linux_probe(denied).0,
            MetricDiagnosticStatus::InsufficientPermissions
        );

        let io_err = probe_paths_with(&["/a"], |_| Err(io::Error::other("eio")));
        assert_eq!(io_err, LinuxProbeOutcome::IoError);
        assert_eq!(
            classify_linux_probe(io_err).0,
            MetricDiagnosticStatus::UnsupportedSensor
        );

        // Readable counter must clear any prior InsufficientPermissions classification.
        let readable = probe_paths_with(&["/a"], |_| Ok(()));
        assert_eq!(readable, LinuxProbeOutcome::Readable);
        assert_eq!(
            classify_linux_probe(readable).0,
            MetricDiagnosticStatus::UnsupportedSensor
        );
    }
}
