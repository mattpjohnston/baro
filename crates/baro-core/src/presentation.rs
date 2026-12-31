use std::fmt::Write as _;

use crate::history::HistoryStore;
use crate::types::{SystemSnapshot, Watts};

pub(crate) fn measured_power(snapshot: &SystemSnapshot) -> Option<(&'static str, Watts)> {
    let cpu = snapshot.cpu.power_w;
    let gpu = snapshot
        .gpus
        .iter()
        .filter_map(|g| g.power_w)
        .map(Watts::value)
        .reduce(|a, b| a + b);
    match (cpu, gpu) {
        (None, None) => None,
        (Some(cpu), None) => Some(("CPU", cpu)),
        (None, Some(gpu)) => Some(("GPU", Watts::new(gpu))),
        (Some(cpu), Some(gpu)) => Some(("CPU+GPU", Watts::new(cpu.value() + gpu))),
    }
}

#[must_use]
pub fn power_label(snapshot: &SystemSnapshot) -> String {
    measured_power(snapshot).map_or_else(String::new, |(scope, watts)| {
        format!("{scope} {:.0}W", watts.value())
    })
}

#[must_use]
pub fn network_rate(snapshot: &SystemSnapshot) -> u64 {
    snapshot
        .network
        .recv_bytes_per_sec
        .saturating_add(snapshot.network.send_bytes_per_sec)
}

#[must_use]
pub fn history_span(history: &HistoryStore) -> String {
    let (Some(first_ms), Some(last_ms)) =
        (history.oldest_timestamp_ms(), history.latest_timestamp_ms())
    else {
        return String::from("No samples");
    };
    let ms = last_ms.saturating_sub(first_ms);
    let secs = ms / 1_000;
    match secs {
        0 if ms == 0 => String::from("1 sample"),
        0 => format!("{ms}ms"),
        1..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs / 60 % 60),
    }
}

#[must_use]
pub fn short_directory(path: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let Some((start, ch)) = path.char_indices().rev().nth(limit - 1) else {
        return path.to_owned();
    };
    if start == 0 {
        return path.to_owned();
    }
    let suffix = path.get(start + ch.len_utf8()..).unwrap_or_default();
    format!("…{suffix}")
}

#[derive(Debug, Default)]
pub struct HistoryPeaks {
    cpu: f32,
    memory: f32,
    gpu: Option<f32>,
    frame: Option<f32>,
    storage: f32,
    events: u64,
}

impl HistoryPeaks {
    #[must_use]
    pub fn from_history(history: &HistoryStore) -> Self {
        Self::from_frames(history.frames())
    }

    #[must_use]
    pub fn from_frames<'a>(
        frames: impl IntoIterator<Item = crate::history::HistoryFrameRef<'a>>,
    ) -> Self {
        let mut peaks = Self::default();
        for frame in frames {
            peaks.record(
                frame.cpu(),
                frame.memory(),
                frame.gpus(),
                frame.frame(),
                frame.storage(),
                frame.network(),
            );
        }
        peaks
    }

    #[must_use]
    pub fn from_samples<'a>(samples: impl IntoIterator<Item = &'a SystemSnapshot>) -> Self {
        let mut peaks = Self::default();
        for sample in samples {
            peaks.record(
                &sample.cpu,
                &sample.memory,
                &sample.gpus,
                sample.frame.as_ref(),
                &sample.storage,
                &sample.network,
            );
        }
        peaks
    }

    fn record(
        &mut self,
        cpu: &crate::types::CpuMetrics,
        memory: &crate::types::MemoryMetrics,
        gpus: &[crate::types::GpuMetrics],
        frame: Option<&crate::types::FrameMetrics>,
        storage: &crate::types::StorageMetrics,
        network: &crate::types::NetworkMetrics,
    ) {
        self.cpu = self.cpu.max(cpu.total_pct.value());
        self.memory = self.memory.max(memory.used_pct.value());
        for gpu in gpus {
            let busy = gpu.busy_pct.value();
            self.gpu = Some(self.gpu.map_or(busy, |prev| prev.max(busy)));
        }
        if let Some(frame) = frame {
            let ms = frame.frametime_ms.value();
            self.frame = Some(self.frame.map_or(ms, |prev| prev.max(ms)));
        }
        self.storage = self.storage.max(storage.busy_pct.value());
        self.events = self.events.max(network.peak_counter_rate());
    }

    #[must_use]
    pub fn label(&self, metric: crate::profiles::Metric) -> String {
        use crate::profiles::Metric;
        match metric {
            Metric::Cpu => format!("{:.0}%", self.cpu),
            Metric::Memory => format!("{:.0}%", self.memory),
            Metric::Gpu => self.gpu.map_or_else(|| "--".into(), |v| format!("{v:.0}%")),
            Metric::Frame => self
                .frame
                .map_or_else(|| "--".into(), |v| format!("{v:.1}ms")),
            Metric::Storage => format!("{:.0}%", self.storage),
            Metric::Network if self.events >= 100_000_000 => {
                format!("{:.1e}/s", self.events as f64)
            }
            Metric::Network => format!("{}/s", self.events),
        }
    }
}

#[must_use]
pub fn storage_context(storage: &crate::types::StorageMetrics) -> String {
    use crate::types::format_rate;
    let qdepth = storage
        .queue_depth
        .map_or_else(String::new, |q| format!("  Q {:.1}", q.value()));
    let wait = storage.psi.map_or_else(String::new, |psi| {
        format!("  {:.1}% stalled", psi.primary_some().value())
    });
    format!(
        "R {}  W {}  {:.1}ms wait{qdepth}{wait}",
        format_rate(storage.read_bytes_per_sec),
        format_rate(storage.write_bytes_per_sec),
        storage.await_ms.value()
    )
}

/// Concise vmstat pressure suffix when swap I/O, heavy major faults, or OOM kills occur.
/// Returns `None` on healthy baselines so displays stay quiet.
#[must_use]
pub fn memory_vmstat_note(mem: &crate::types::MemoryMetrics) -> Option<String> {
    if let Some(kills) = mem.oom_kills_delta.filter(|&n| n > 0) {
        return Some(format!("OOM +{kills}"));
    }
    let swap_in = mem.swap_in_pages_per_sec.unwrap_or(0);
    let swap_out = mem.swap_out_pages_per_sec.unwrap_or(0);
    if swap_in > 0 || swap_out > 0 {
        return Some(format!("Swap I/O {swap_in}/{swap_out} pg/s"));
    }
    if let Some(majflt) = mem.major_faults_per_sec.filter(|&n| n >= 10) {
        return Some(format!("Majflt {majflt}/s"));
    }
    None
}

/// Sentence-case one-line summary of the highest-priority active cgroup v2 workload.
/// Prefers leaf scopes/services over parent slices; returns `None` when none are active.
#[must_use]
pub fn top_active_cgroup_summary(cgroups: &[crate::types::CgroupSample]) -> Option<String> {
    let pool_has_leaf = cgroups.iter().any(|cg| cg.is_leaf);
    let top = cgroups
        .iter()
        .filter(|cg| !pool_has_leaf || cg.is_leaf)
        .filter(|cg| {
            cg.oom_kills_delta > 0
                || cg.cpu_pct.value() > 0.0
                || cg.io_read_bytes_per_sec > 0
                || cg.io_write_bytes_per_sec > 0
                || cg.memory_current.as_u64() > 0
        })
        .max_by(|a, b| {
            (a.oom_kills_delta > 0)
                .cmp(&(b.oom_kills_delta > 0))
                .then_with(|| a.oom_kills_delta.cmp(&b.oom_kills_delta))
                .then_with(|| a.cpu_pct.cmp(&b.cpu_pct))
                .then_with(|| {
                    a.io_read_bytes_per_sec
                        .saturating_add(a.io_write_bytes_per_sec)
                        .cmp(
                            &b.io_read_bytes_per_sec
                                .saturating_add(b.io_write_bytes_per_sec),
                        )
                })
                .then_with(|| a.memory_current.cmp(&b.memory_current))
        })?;
    let mut summary = format!(
        "{} · {:.0}% CPU · {}",
        top.short_name(),
        top.cpu_pct.value(),
        top.memory_current.format_compact()
    );
    if top.oom_kills_delta > 0 {
        let _ = write!(summary, " · OOM +{}", top.oom_kills_delta);
    }
    Some(summary)
}
