#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::net::TcpListener;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use baro_core::collector::{CollectError, Collector};
use baro_core::history::{
    AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES, compact_snapshot_processes,
};
use baro_core::hosts::PeerStatus;
use baro_core::protocol::{
    ClientRequest, PROTOCOL_VERSION, ServerMessage, StreamFrame, read_frame_bounded, write_frame,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Bytes, HostId, NonNegF32, Pid, ProcessSample, SystemSnapshot};
use baro_tui::app::AppState;
use baro_tui::theme::{ThemeKind, ThemePalette};
use barod::server::{DaemonConfig, DaemonServer};
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static CLI_SEQ: AtomicU64 = AtomicU64::new(0);

struct CliSandbox(PathBuf);

impl Drop for CliSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl CliSandbox {
    fn new(tag: &str) -> io::Result<Self> {
        let seq = CLI_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("bhs-{}-{tag}-{seq}", std::process::id()));
        fs::create_dir_all(&root)?;
        Ok(Self(root))
    }

    // REASON(2026-12-28): Integration E2E test invokes the compiled `baro` CLI binary against isolated daemons.
    #[expect(clippy::disallowed_types)]
    fn json(&self, args: &[&str]) -> TestResult<Value> {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_baro"))
            .env("XDG_RUNTIME_DIR", &self.0)
            .env("XDG_CONFIG_HOME", &self.0)
            .env("BARO_HOSTS_PATH", self.0.join("hosts.json"))
            .env("BARO_LENSES_PATH", self.0.join("lenses.json"))
            .env("NO_COLOR", "1")
            .args(args)
            .output()?;
        assert!(
            out.status.success() && out.stderr.is_empty(),
            "{args:?}: {out:?}"
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    }
}

struct DenseCollector {
    sim: SimCollector,
    workers: Vec<ProcessSample>,
}

impl DenseCollector {
    fn new(seed: u64, scenario: SimScenario, proc_count: u32) -> TestResult<Self> {
        let mut workers = Vec::with_capacity(usize::try_from(proc_count).unwrap_or(96));
        for i in 0..proc_count {
            workers.push(ProcessSample {
                pid: Pid::new(3_000 + i).ok_or("valid worker pid")?,
                ppid: 1,
                name: Arc::from("worker"),
                cmdline: Arc::from("worker"),
                cwd: Some(Arc::from(format!("/work/slot-{i}"))),
                session_tag: Some(Arc::from(format!("job-{}", i / 8))),
                cpu_pct: NonNegF32::new(if i < 20 { 5.0 } else { 0.0 }),
                rss: Bytes((12 + u64::from(i)) * 1024 * 1024),
                vram: Bytes(0),
                io_bytes_per_sec: 0,
            });
        }
        Ok(Self {
            sim: SimCollector::with_scenario(seed, scenario),
            workers,
        })
    }

    fn preseed(&mut self, count: usize) -> Result<Vec<SystemSnapshot>, CollectError> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.collect()?);
        }
        Ok(out)
    }
}

impl Collector for DenseCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let mut snap = self.sim.collect()?;
        snap.processes.clone_from(&self.workers);
        Ok(snap)
    }
}

#[test]
fn aged_compacted_daemon_history_cli_preserves_schema_partial_flags_and_exact_pairs() -> TestResult
{
    let cli = CliSandbox::new("aged")?;
    let mut collector = DenseCollector::new(7, SimScenario::MlDataloader, 96)?;
    let preseed = collector.preseed(100)?;
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 60_000,
            history_capacity: NonZeroUsize::MIN.saturating_add(199),
            preseed,
            ..DaemonConfig::default()
        },
    )?;
    let (addr, accept_h) = server.serve_tcp("127.0.0.1:0")?;
    let uri = format!("tcp://{addr}");

    let listing = cli.json(&["history", "--host", &uri, "--json"])?;
    assert_eq!(
        listing.get("sample_count").and_then(Value::as_u64),
        Some(100)
    );
    let samples = listing
        .get("samples")
        .and_then(Value::as_array)
        .ok_or("missing samples array")?;
    assert_eq!(samples.len(), 100);
    let aged_cutoff = 100 - AGED_FULL_RECENT_FRAMES;
    for (idx, row) in samples.iter().enumerate() {
        assert_eq!(
            row.get("partial").and_then(Value::as_bool),
            Some(idx < aged_cutoff),
            "row {idx} partial flag mismatch"
        );
    }

    let mut peak = cli.json(&["history", "--host", &uri, "--peak", "--json"])?;
    let period = peak
        .as_object_mut()
        .ok_or("peak json object")?
        .remove("baseline_period")
        .ok_or("missing baseline_period")?;
    assert_eq!(
        period.get("short_history").and_then(Value::as_bool),
        Some(false)
    );
    let before = peak
        .get("before_ms")
        .and_then(Value::as_u64)
        .ok_or("before_ms")?
        .to_string();
    let after = peak
        .get("after_ms")
        .and_then(Value::as_u64)
        .ok_or("after_ms")?
        .to_string();
    let exact = cli.json(&[
        "history", "--host", &uri, "--from", &before, "--to", &after, "--json",
    ])?;
    assert_eq!(peak, exact);

    let explain = cli.json(&["history", "--host", &uri, "--explain-auto", "--json"])?;
    assert_eq!(
        explain.get("sample_count").and_then(Value::as_u64),
        Some(100)
    );
    assert!(
        explain
            .pointer("/samples/0/auto_reason")
            .and_then(Value::as_str)
            .is_some()
    );

    server.shutdown();
    accept_h.join().map_err(|_| "tcp listener panicked")?;
    Ok(())
}

#[test]
fn history_cli_falls_back_cleanly_against_legacy_daemon() -> TestResult {
    let cli = CliSandbox::new("legacy")?;
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(90);

    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let frames_srv = frames.clone();

    let srv = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !stop_srv.load(Ordering::Acquire) && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut sock, _)) => {
                    let _ = sock.set_nonblocking(false);
                    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
                    match read_frame_bounded::<_, ClientRequest>(
                        &mut sock,
                        Duration::from_secs(2),
                        None,
                    ) {
                        Ok(Some(ClientRequest::Ping { nonce })) => {
                            let _ = write_frame(
                                &mut sock,
                                &ServerMessage::Pong {
                                    nonce,
                                    server_ts_ms: 1,
                                },
                            );
                            // Consume unknown RequestHistory and close cleanly (legacy daemon EOF).
                            let _ = read_frame_bounded::<_, ClientRequest>(
                                &mut sock,
                                Duration::from_secs(2),
                                None,
                            );
                        }
                        Ok(Some(ClientRequest::RequestBackfill { .. })) => {
                            let Ok(host_id) = HostId::new("linux-ml") else {
                                continue;
                            };
                            let _ = write_frame(
                                &mut sock,
                                &ServerMessage::Hello {
                                    protocol_version: PROTOCOL_VERSION,
                                    host_id,
                                    history_len: frames_srv.len(),
                                    history_capacity: 120,
                                    tick_ms: 1_000,
                                },
                            );
                            let wire_frames: Vec<StreamFrame> = frames_srv
                                .iter()
                                .cloned()
                                .map(|s| StreamFrame::Full(Box::new(s)))
                                .collect();
                            let _ = write_frame(
                                &mut sock,
                                &ServerMessage::Backfill {
                                    frames: wire_frames,
                                    done: true,
                                },
                            );
                        }
                        _ => {}
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let uri = format!("tcp://{addr}");
    let listed = cli.json(&["history", "--host", &uri, "--json"])?;
    assert_eq!(listed.get("sample_count").and_then(Value::as_u64), Some(90));
    let mut peak = cli.json(&["history", "--host", &uri, "--peak", "--json"])?;
    let _ = peak
        .as_object_mut()
        .ok_or("peak object")?
        .remove("baseline_period");
    let before = peak
        .get("before_ms")
        .and_then(Value::as_u64)
        .ok_or("before")?
        .to_string();
    let after = peak
        .get("after_ms")
        .and_then(Value::as_u64)
        .ok_or("after")?
        .to_string();
    let exact = cli.json(&[
        "history", "--host", &uri, "--from", &before, "--to", &after, "--json",
    ])?;
    assert_eq!(peak, exact);

    stop.store(true, Ordering::Release);
    srv.join().map_err(|_| "legacy mock server panicked")?;
    Ok(())
}

#[test]
fn host_switching_latency_across_aged_multi_host_rings_stays_under_8ms() -> TestResult {
    let specs = vec![
        (HostId::new("local")?, PeerStatus::Local),
        (
            HostId::new("linux-ml")?,
            PeerStatus::Connected {
                rtt_ms: Some(1),
                transport: String::from("tcp"),
            },
        ),
        (
            HostId::new("win-gaming")?,
            PeerStatus::Connected {
                rtt_ms: Some(2),
                transport: String::from("tcp"),
            },
        ),
        (
            HostId::new("mac-studio")?,
            PeerStatus::Connected {
                rtt_ms: Some(3),
                transport: String::from("pair"),
            },
        ),
    ];
    let mut app = AppState::with_peers(specs, 0, ThemePalette::from_kind(ThemeKind::Inherit));

    // Populate each of the 4 hosts with a full 900-frame aged ring (870 compacted + 30 full recent).
    let scenarios = [
        SimScenario::MlDataloader,
        SimScenario::MlDataloader,
        SimScenario::GamingStutter,
        SimScenario::AgentsMemory,
    ];
    for (host_idx, scenario) in scenarios.into_iter().enumerate() {
        let mut collector = DenseCollector::new(10 + host_idx as u64, scenario, 512)?;
        let mut frames = collector.preseed(900)?;
        let keep_start = frames.len().saturating_sub(AGED_FULL_RECENT_FRAMES);
        for (idx, frame) in frames.iter_mut().enumerate() {
            if idx < keep_start {
                compact_snapshot_processes(frame, AGED_COMPACT_MAX_PROCESSES);
            }
        }
        app.push_peer_backfill(host_idx, frames);
    }

    // Warm up once, then measure 40 host switches across all 4 populated 900-frame rings.
    app.switch_host(1);
    app.switch_host(0);

    let mut samples_us = Vec::with_capacity(40);
    for step in 0..40_usize {
        let target = (step + 1) % 4;
        let t0 = Instant::now();
        app.switch_host(target);
        let elapsed_us = t0.elapsed().as_micros();
        assert_eq!(app.active_host_index(), target);
        assert_eq!(app.history.len(), 900);
        samples_us.push(elapsed_us);
    }
    samples_us.sort_unstable();
    let median_us = samples_us
        .get(samples_us.len() / 2)
        .copied()
        .unwrap_or(u128::MAX);
    if let Ok(out_path) = std::env::var("BARO_HOST_SWITCH_LATENCY_OUT") {
        let p95_us = samples_us
            .get((samples_us.len() * 95) / 100)
            .copied()
            .unwrap_or(median_us);
        let max_us = samples_us.last().copied().unwrap_or(median_us);
        let report = serde_json::json!({
            "switches": samples_us.len(),
            "median_us": median_us,
            "p95_us": p95_us,
            "max_us": max_us,
            "samples_us": samples_us,
        });
        fs::write(out_path, serde_json::to_vec_pretty(&report)?)?;
    }
    // In debug builds, unoptimized workload grouping on 512 processes runs ~10x slower than release;
    // enforce the strict 8 ms budget in optimized builds and a tight 25 ms ceiling in debug builds.
    let budget_us: u128 = if cfg!(debug_assertions) {
        25_000
    } else {
        8_000
    };
    assert!(
        median_us < budget_us,
        "median host switch latency {median_us} us exceeded {budget_us} us budget (all samples us: {samples_us:?})"
    );
    Ok(())
}
