use std::io::{self, Write};
use std::num::NonZeroUsize;

use baro_core::comparison::{BaselinePeriod, compare, partial_processes, peak_pair};
use baro_core::history::HistoryStore;
use baro_core::hosts::Endpoint;
use baro_core::lens::evaluate;
use baro_core::types::{Lens, SystemSnapshot};
use barod::client::{
    HistoryFetchError, HistorySummaryResult, fetch_backfill_window, fetch_history_exact_pair,
    fetch_history_peak_pair, fetch_history_summary,
};
use clap::{CommandFactory, Parser, error::ErrorKind};

use crate::{CliScenario, demo_history};

#[derive(Debug, Parser)]
#[command(name = "baro history")]
pub(super) struct HistoryArgs {
    /// Earlier sample, in exact Unix milliseconds from the listing.
    #[arg(long, value_name = "MS", requires = "to")]
    from: Option<u64>,
    /// Later sample, in exact Unix milliseconds from the listing.
    #[arg(long, value_name = "MS", requires = "from")]
    to: Option<u64>,
    /// Compare the strongest incident with its preceding unconstrained baseline.
    #[arg(long, conflicts_with_all = ["from", "to"])]
    peak: bool,
    /// Explain which visible lens Auto would pick for each listed sample.
    #[arg(long, conflicts_with_all = ["from", "to", "peak"])]
    explain_auto: bool,
    #[command(flatten)]
    source: HistorySource,
    /// Print structured JSON output to stdout.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, clap::Args)]
struct HistorySource {
    /// Target host label or endpoint URI (`unix://`, `tcp://`, `ssh://`).
    #[arg(long, value_name = "HOST", conflicts_with_all = ["demo", "demo_scenario"])]
    host: Option<String>,
    /// Use deterministic simulated history without contacting the daemon.
    #[arg(long)]
    demo: bool,
    /// Select the simulation scenario.
    #[arg(long, value_enum, requires = "demo")]
    demo_scenario: Option<CliScenario>,
}

struct LiveTarget {
    safe_label: Option<String>,
    endpoints: Vec<Endpoint>,
    is_local: bool,
}

fn resolve_live_target(source: &HistorySource) -> Result<LiveTarget, Box<dyn std::error::Error>> {
    if let Some(target) = &source.host {
        let (safe_label, endpoints) = crate::resolve_cli_host_endpoints(target, "--host")?;
        return Ok(LiveTarget {
            safe_label,
            endpoints,
            is_local: false,
        });
    }
    #[cfg(unix)]
    let endpoint = Endpoint::Unix(barod::server::default_socket_path());
    #[cfg(not(unix))]
    let endpoint = Endpoint::parse(&format!("tcp://{}", barod::server::default_tcp_addr()))?;
    Ok(LiveTarget {
        safe_label: None,
        endpoints: vec![endpoint],
        is_local: true,
    })
}

fn format_transport_error(target: &LiveTarget, err: &baro_core::collector::CollectError) -> String {
    if target.is_local {
        return format!("Cannot read local history. Check 'baro server status'. {err}");
    }
    match target.safe_label.as_deref() {
        Some(label) => format!(
            "Cannot read history for host {label}. Check connectivity and daemon version with 'baro hosts check'."
        ),
        None => String::from(
            "Cannot read history from requested endpoint. Check connectivity and daemon version with 'baro hosts check'.",
        ),
    }
}

fn format_fetch_error(target: &LiveTarget, err: HistoryFetchError) -> Box<dyn std::error::Error> {
    match err {
        HistoryFetchError::Transport(ref collect_err) => {
            format_transport_error(target, collect_err).into()
        }
        other => other.to_string().into(),
    }
}

pub(super) fn run(args: &HistoryArgs) -> Result<(), Box<dyn std::error::Error>> {
    let exact = args.from.zip(args.to);
    if exact.is_some_and(|(from, to)| from >= to) {
        HistoryArgs::command()
            .error(
                ErrorKind::ValueValidation,
                "--from must be earlier than --to",
            )
            .exit();
    }

    let mut out = io::stdout().lock();
    if !args.source.demo {
        let target = resolve_live_target(&args.source)?;
        if let Some((from, to)) = exact {
            let pair = fetch_history_exact_pair(&target.endpoints, from, to)
                .map_err(|err| format_fetch_error(&target, err))?;
            return emit_comparison(&mut out, &pair.before, &pair.after, None, args);
        }
        if args.peak {
            let pair = fetch_history_peak_pair(&target.endpoints)
                .map_err(|err| format_fetch_error(&target, err))?;
            return emit_comparison(
                &mut out,
                &pair.before,
                &pair.after,
                pair.baseline_period,
                args,
            );
        }
        if !args.explain_auto {
            let summary = fetch_history_summary(&target.endpoints, None, None)
                .map_err(|err| format_fetch_error(&target, err))?;
            emit_summary_list(&mut out, &summary, args)?;
            return Ok(());
        }
        let frames = fetch_backfill_window(&target.endpoints, None, None, None)
            .map(|batch| batch.frames)
            .map_err(|err| format_transport_error(&target, &err))?;
        return run_on_frames(&mut out, frames, exact, args);
    }

    let frames = demo_history(args.source.demo_scenario.unwrap_or_default()).1;
    run_on_frames(&mut out, frames, exact, args)
}

fn run_on_frames(
    out: &mut impl Write,
    frames: Vec<SystemSnapshot>,
    exact: Option<(u64, u64)>,
    args: &HistoryArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let capacity =
        NonZeroUsize::new(frames.len()).ok_or("No samples retained by the selected daemon")?;
    let mut history = HistoryStore::new(capacity);
    for sample in frames {
        // The ring normally advances duplicate timestamps. An exact query must never invent one.
        if let Some(previous) = history.latest() {
            if previous.host.id != sample.host.id {
                return Err("History contains samples from different hosts".into());
            }
            if previous.timestamp_ms >= sample.timestamp_ms {
                return Err("History timestamps are duplicated or out of order".into());
            }
        }
        history.push(sample);
    }
    let first = history.get(0).ok_or("No retained history")?.into_owned();
    let last = history.latest().ok_or("No retained history")?.clone();
    let (before, after, period) = if let Some((from, to)) = exact {
        let sample = |ms| {
            let reason = if ms < first.timestamp_ms {
                "Requested time precedes retained history"
            } else if ms > last.timestamp_ms {
                "Requested time follows the latest sample"
            } else {
                "No exact reading within this interval"
            };
            history.exact_index(ms).and_then(|i| history.get(i)).map(std::borrow::Cow::into_owned)
                .ok_or_else(|| format!(
                    "No sample at {ms} ms on {}. {reason}. Retained range {} to {} ms. Omit --from and --to to list available samples.",
                    first.host.id.as_str(), first.timestamp_ms, last.timestamp_ms
                ))
        };
        (sample(from)?, sample(to)?, None)
    } else if args.peak {
        let (before, after) = peak_pair(&history).ok_or_else(|| {
            if history.find_peak_spike_index().is_some() {
                "No clear baseline retained before the peak"
            } else {
                "No pressure spike in retained history"
            }
        })?;
        (
            history
                .get(before.index)
                .ok_or("Missing baseline sample")?
                .into_owned(),
            history
                .get(after)
                .ok_or("Missing peak sample")?
                .into_owned(),
            Some(before.period),
        )
    } else {
        return Ok(list(out, &history, &first, &last, args)?);
    };

    emit_comparison(out, &before, &after, period, args)
}

fn emit_comparison(
    out: &mut impl Write,
    before: &SystemSnapshot,
    after: &SystemSnapshot,
    period: Option<BaselinePeriod>,
    args: &HistoryArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let comparison = compare(before, after)
        .ok_or("Expected increasing timestamps on one host")?
        .with_baseline_period(period);
    if args.json {
        write_json(out, &comparison, args.source.demo)?;
    } else {
        if args.source.demo {
            writeln!(out, "Sample data")?;
        }
        writeln!(out, "Host {}", comparison.host.as_str())?;
        if let Some(period) = comparison.baseline_period {
            writeln!(
                out,
                "Baseline period {} to {} ms",
                period.first_ms, period.last_ms
            )?;
        }
        for line in comparison.lines(10) {
            writeln!(out, "{line}")?;
        }
    }
    Ok(())
}

fn write_json(out: &mut impl Write, data: &impl serde::Serialize, demo: bool) -> io::Result<()> {
    // Serializing through a JSON value widens f32 readings and invents extra decimal places.
    #[derive(serde::Serialize)]
    struct HistoryOutput<'a, T> {
        #[serde(flatten)]
        data: &'a T,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<&'static str>,
    }
    serde_json::to_writer(
        &mut *out,
        &HistoryOutput {
            data,
            source: demo.then_some("demo"),
        },
    )?;
    writeln!(out)
}

fn emit_summary_list(
    out: &mut impl Write,
    summary: &HistorySummaryResult,
    args: &HistoryArgs,
) -> io::Result<()> {
    if args.json {
        let samples: Vec<_> = summary
            .samples
            .iter()
            .map(|row| {
                serde_json::json!({
                    "timestamp_ms": row.timestamp_ms,
                    "health": row.health,
                    "partial": row.partial,
                })
            })
            .collect();
        let listing = serde_json::json!({
            "host": summary.host_id,
            "first_ms": summary.first_ms,
            "last_ms": summary.last_ms,
            "sample_count": summary.sample_count,
            "samples": samples
        });
        write_json(out, &listing, args.source.demo)
    } else {
        writeln!(
            out,
            "Host {}  {} samples",
            summary.host_id.as_str(),
            summary.sample_count
        )?;
        writeln!(
            out,
            "Retained {} to {} ms",
            summary.first_ms, summary.last_ms
        )?;
        for row in &summary.samples {
            let warning = if row.partial {
                "  Partial process data"
            } else {
                ""
            };
            writeln!(out, "{}  {}{warning}", row.timestamp_ms, row.health.label())?;
        }
        Ok(())
    }
}

fn list(
    out: &mut impl Write,
    history: &HistoryStore,
    first: &SystemSnapshot,
    last: &SystemSnapshot,
    args: &HistoryArgs,
) -> io::Result<()> {
    let lenses = args
        .explain_auto
        .then(barod::client::load_lenses)
        .transpose()?;
    let samples = history.iter().map(|s| {
        (
            s.timestamp_ms,
            evaluate(&s, Lens::General).health,
            partial_processes(&s),
            lenses.as_ref().map(|book| book.auto_reason(&s)),
        )
    });
    if args.json {
        let samples: Vec<_> = samples
            .map(|(timestamp_ms, health, partial, reason)| {
                let mut row = serde_json::json!({
                    "timestamp_ms": timestamp_ms, "health": health, "partial": partial
                });
                if let (Some(reason), Some(fields)) = (reason, row.as_object_mut()) {
                    fields.insert("auto_reason".into(), reason.into());
                }
                row
            })
            .collect();
        let listing = serde_json::json!({
            "host": first.host.id,
            "first_ms": first.timestamp_ms,
            "last_ms": last.timestamp_ms,
            "sample_count": history.len(),
            "samples": samples
        });
        write_json(out, &listing, args.source.demo)
    } else {
        if args.source.demo {
            writeln!(out, "Sample data")?;
        }
        writeln!(
            out,
            "Host {}  {} samples",
            first.host.id.as_str(),
            history.len()
        )?;
        writeln!(
            out,
            "Retained {} to {} ms",
            first.timestamp_ms, last.timestamp_ms
        )?;
        for (ms, health, partial, reason) in samples {
            let warning = if partial {
                "  Partial process data"
            } else {
                ""
            };
            write!(out, "{ms}  {}{warning}", health.label())?;
            if let Some(reason) = reason {
                write!(out, "  Auto: {reason}")?;
            }
            writeln!(out)?;
        }
        Ok(())
    }
}
