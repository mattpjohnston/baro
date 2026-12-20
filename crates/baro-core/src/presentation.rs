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
    let (Some(first), Some(last)) = (history.get(0), history.latest()) else {
        return String::from("No samples");
    };
    let ms = last.timestamp_ms.saturating_sub(first.timestamp_ms);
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
        Self::from_samples(history.iter())
    }

    #[must_use]
    pub fn from_samples<'a>(samples: impl IntoIterator<Item = &'a SystemSnapshot>) -> Self {
        let mut peaks = Self::default();
        for sample in samples {
            peaks.cpu = peaks.cpu.max(sample.cpu.total_pct.value());
            peaks.memory = peaks.memory.max(sample.memory.used_pct.value());
            for gpu in &sample.gpus {
                let busy = gpu.busy_pct.value();
                peaks.gpu = Some(peaks.gpu.map_or(busy, |prev| prev.max(busy)));
            }
            if let Some(frame) = &sample.frame {
                let ms = frame.frametime_ms.value();
                peaks.frame = Some(peaks.frame.map_or(ms, |prev| prev.max(ms)));
            }
            peaks.storage = peaks.storage.max(sample.storage.busy_pct.value());
            peaks.events = peaks.events.max(sample.network.peak_counter_rate());
        }
        peaks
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
    let wait = storage.psi.map_or_else(String::new, |psi| {
        format!("  {:.1}% stalled", psi.primary_some().value())
    });
    format!(
        "R {}  W {}  {:.1}ms wait{wait}",
        format_rate(storage.read_bytes_per_sec),
        format_rate(storage.write_bytes_per_sec),
        storage.await_ms.value()
    )
}
