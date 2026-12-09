use std::fmt;
use std::num::NonZeroU32;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Validation failure for domain refinement types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainError {
    /// Numeric value was non-finite or outside its valid range.
    InvalidNumber {
        field: &'static str,
        detail: &'static str,
    },
    /// Identifier was empty or whitespace-only.
    EmptyIdentifier { field: &'static str },
}

impl fmt::Display for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidNumber { field, detail } => write!(f, "invalid {field}: {detail}"),
            Self::EmptyIdentifier { field } => write!(f, "{field} cannot be empty"),
        }
    }
}

impl std::error::Error for DomainError {}

/// Finite percentage strictly bounded to `0.0..=100.0`.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Percent(f32);

impl Percent {
    /// Zero percent.
    pub const ZERO: Self = Self(0.0);

    /// Saturating constructor: non-finite inputs become `0.0`, otherwise clamped to `0.0..=100.0`.
    #[must_use]
    pub fn new(raw: f32) -> Self {
        if raw.is_finite() {
            Self(raw.clamp(0.0, 100.0))
        } else {
            Self::ZERO
        }
    }

    /// Fallible constructor rejecting non-finite or out-of-range values.
    ///
    /// # Errors
    /// Returns [`DomainError::InvalidNumber`] when `raw` is non-finite or outside `0.0..=100.0`.
    pub fn try_new(raw: f32) -> Result<Self, DomainError> {
        if !raw.is_finite() || !(0.0..=100.0).contains(&raw) {
            return Err(DomainError::InvalidNumber {
                field: "percent",
                detail: "must be finite within 0.0..=100.0",
            });
        }
        Ok(Self(raw))
    }

    /// Computes `(numerator / denominator) * 100.0`, returning `0%` if `denominator == 0`.
    #[must_use]
    pub fn from_ratio(numerator: u64, denominator: u64) -> Self {
        if denominator == 0 {
            return Self::ZERO;
        }
        let ratio = (numerator as f64 / denominator as f64) * 100.0;
        Self::new(ratio as f32)
    }

    /// Underlying bounded percentage value.
    #[must_use]
    pub const fn value(self) -> f32 {
        self.0
    }
}

impl Serialize for Percent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0)
    }
}

impl<'de> Deserialize<'de> for Percent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = f32::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Byte quantity wrapper with compact formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct Bytes(pub u64);

impl Bytes {
    /// Raw byte count.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Formats bytes using concise binary suffixes (`G`, `M`, `K`, `B`).
    #[must_use]
    pub fn format_compact(self) -> String {
        const KIB: f64 = 1024.0;
        const MIB: f64 = 1024.0 * 1024.0;
        const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

        let val = self.0 as f64;
        if val >= GIB {
            format!("{:.1}G", val / GIB)
        } else if val >= MIB {
            format!("{:.0}M", val / MIB)
        } else if val >= KIB {
            format!("{:.0}K", val / KIB)
        } else {
            format!("{}B", self.0)
        }
    }
}

/// Finite non-negative electrical power in watts.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Watts(f32);

impl Watts {
    /// Saturating constructor clamping negative/non-finite inputs to `0.0`.
    #[must_use]
    pub fn new(raw: f32) -> Self {
        if raw.is_finite() {
            Self(raw.max(0.0))
        } else {
            Self(0.0)
        }
    }

    /// Raw wattage.
    #[must_use]
    pub const fn value(self) -> f32 {
        self.0
    }
}

impl Serialize for Watts {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0)
    }
}

impl<'de> Deserialize<'de> for Watts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = f32::deserialize(deserializer)?;
        if !raw.is_finite() || raw < 0.0 {
            return Err(serde::de::Error::custom("watts must be finite and >= 0.0"));
        }
        Ok(Self(raw))
    }
}

/// Finite temperature in degrees Celsius bounded to `-100.0..=250.0`.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Celsius(f32);

impl Celsius {
    /// Clamped constructor; rejects non-finite values with `None`.
    #[must_use]
    pub fn new(raw: f32) -> Option<Self> {
        if raw.is_finite() {
            Some(Self(raw.clamp(-100.0, 250.0)))
        } else {
            None
        }
    }

    /// Raw degrees Celsius.
    #[must_use]
    pub const fn value(self) -> f32 {
        self.0
    }
}

impl Serialize for Celsius {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0)
    }
}

impl<'de> Deserialize<'de> for Celsius {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = f32::deserialize(deserializer)?;
        Self::new(raw).ok_or_else(|| serde::de::Error::custom("celsius must be finite"))
    }
}

/// Finite non-negative duration in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Millis(f32);

impl Millis {
    /// Zero milliseconds.
    pub const ZERO: Self = Self(0.0);

    /// Saturating constructor clamping negative/non-finite inputs to `0.0`.
    #[must_use]
    pub fn new(raw: f32) -> Self {
        if raw.is_finite() {
            Self(raw.max(0.0))
        } else {
            Self::ZERO
        }
    }

    /// Raw milliseconds.
    #[must_use]
    pub const fn value(self) -> f32 {
        self.0
    }
}

impl Serialize for Millis {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0)
    }
}

impl<'de> Deserialize<'de> for Millis {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = f32::deserialize(deserializer)?;
        if !raw.is_finite() || raw < 0.0 {
            return Err(serde::de::Error::custom("millis must be finite and >= 0.0"));
        }
        Ok(Self(raw))
    }
}

/// Non-zero OS process ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Pid(NonZeroU32);

impl Pid {
    /// Minimum valid process ID (`1`).
    pub const ONE: Self = Self(NonZeroU32::MIN);

    /// Wraps a raw `u32`, returning `None` for `0`.
    #[must_use]
    pub const fn new(raw: u32) -> Option<Self> {
        match NonZeroU32::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Raw numeric PID.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Validated non-empty host identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct HostId(String);

impl HostId {
    /// Default fallback host ID when no validated hostname is supplied.
    #[must_use]
    pub fn localhost() -> Self {
        Self(String::from("localhost"))
    }

    /// Validates and normalizes a host identifier.
    ///
    /// # Errors
    /// Returns [`DomainError::EmptyIdentifier`] when trimmed input is empty.
    pub fn new(raw: impl Into<String>) -> Result<Self, DomainError> {
        let trimmed = raw.into().trim().to_string();
        if trimmed.is_empty() {
            return Err(DomainError::EmptyIdentifier { field: "host_id" });
        }
        Ok(Self(trimmed))
    }

    /// Borrowed host identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for HostId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Active telemetry lens shaping subsystem emphasis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Lens {
    #[default]
    Auto,
    Agents,
    MlCompute,
    Gaming,
}

impl Lens {
    /// Human-readable sentence-case lens label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Agents => "Agents",
            Self::MlCompute => "ML & Compute",
            Self::Gaming => "Gaming",
        }
    }

    /// Maps shortcut digit `'1'..='4'` to a lens.
    #[must_use]
    pub const fn from_key(key: char) -> Option<Self> {
        match key {
            '1' => Some(Self::Auto),
            '2' => Some(Self::Agents),
            '3' => Some(Self::MlCompute),
            '4' => Some(Self::Gaming),
            _ => None,
        }
    }
}

/// Overall system health state ordered by severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HealthState {
    Healthy,
    Pressured,
    Stalled,
}

impl HealthState {
    /// Human-readable status verdict.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Healthy => "Healthy",
            Self::Pressured => "Pressured",
            Self::Stalled => "Stalled",
        }
    }
}

/// Rex-inspired semantic attention grouping for workloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AttentionBucket {
    Pressured,
    Active,
    Idle,
}

impl AttentionBucket {
    /// Sentence-case bucket heading.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pressured => "Pressured",
            Self::Active => "Active",
            Self::Idle => "Idle",
        }
    }
}

/// Linux Pressure Stall Information (`some` / `full` 10-second averages).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PsiMetric {
    pub some_avg10: Percent,
    pub full_avg10: Percent,
}

/// Static + slow-changing host metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub id: HostId,
    pub os_name: String,
    pub hardware_summary: String,
    pub uptime_secs: u64,
}

/// Aggregate and per-core CPU telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpuMetrics {
    pub total_pct: Percent,
    pub per_core_pct: Vec<Percent>,
    pub temp_c: Option<Celsius>,
    pub psi: Option<PsiMetric>,
    pub run_queue_len: u32,
}

/// Memory breakdown emphasizing working/reclaimable distinction and pressure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryMetrics {
    pub total: Bytes,
    pub available: Bytes,
    pub active_anon: Bytes,
    pub cache: Bytes,
    pub swap_total: Bytes,
    pub swap_used: Bytes,
    pub compressed: Option<Bytes>,
    pub pageouts_per_sec: Option<u64>,
    pub pressure_pct: Percent,
    pub psi: Option<PsiMetric>,
}

/// GPU / accelerator telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuMetrics {
    pub index: u32,
    pub name: String,
    pub busy_pct: Percent,
    pub vram_used: Bytes,
    pub vram_total: Bytes,
    pub power_w: Option<Watts>,
    pub temp_c: Option<Celsius>,
    pub junction_temp_c: Option<Celsius>,
    pub fan_rpm: Option<u32>,
    pub throttled: bool,
}

/// Block storage utilization, throughput, latency, and PSI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageMetrics {
    pub read_bytes_per_sec: u64,
    pub write_bytes_per_sec: u64,
    pub busy_pct: Percent,
    pub await_ms: Millis,
    pub psi: Option<PsiMetric>,
}

/// Network throughput and packet drop counters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkMetrics {
    pub recv_bytes_per_sec: u64,
    pub send_bytes_per_sec: u64,
    pub drop_count: u64,
}

/// Frame pacing metrics for Gaming Lens (`PresentMon` on Windows).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameMetrics {
    pub frametime_ms: Millis,
    pub gpu_busy_ms: Millis,
    pub one_pct_low_fps: f32,
    pub target_name: String,
}

/// Single OS process reading before tree rollup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessSample {
    pub pid: Pid,
    pub ppid: u32,
    pub name: String,
    pub cmdline: String,
    pub cwd: Option<String>,
    pub rex_block: Option<String>,
    pub cpu_pct: f32,
    pub rss: Bytes,
    pub vram: Bytes,
    pub io_bytes_per_sec: u64,
}

/// Complete point-in-time system snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemSnapshot {
    pub timestamp_ms: u64,
    pub host: HostInfo,
    pub cpu: CpuMetrics,
    pub memory: MemoryMetrics,
    pub gpus: Vec<GpuMetrics>,
    pub storage: StorageMetrics,
    pub network: NetworkMetrics,
    pub frame: Option<FrameMetrics>,
    pub processes: Vec<ProcessSample>,
    pub collector_duration_us: u64,
}

/// Formats bytes/sec throughput cleanly (`120M/s`, `8.4K/s`).
#[must_use]
pub fn format_rate(bytes_per_sec: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

    let val = bytes_per_sec as f64;
    if val >= GIB {
        format!("{:.1}G/s", val / GIB)
    } else if val >= MIB {
        format!("{:.0}M/s", val / MIB)
    } else if val >= KIB {
        format!("{:.0}K/s", val / KIB)
    } else {
        format!("{bytes_per_sec}B/s")
    }
}

/// Formats seconds into concise uptime (`14d 03h`, `4h 22m`, `12m`).
#[must_use]
pub fn format_uptime(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("up {days}d {hours:02}h")
    } else if hours > 0 {
        format!("up {hours}h {mins:02}m")
    } else {
        format!("up {mins}m")
    }
}
