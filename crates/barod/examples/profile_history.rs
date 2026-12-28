use std::num::NonZeroUsize;
use std::sync::Arc;

use baro_core::collector::{CollectError, Collector};
use baro_core::sim::SimCollector;
use baro_core::types::{Bytes, NonNegF32, Pid, ProcessSample, SystemSnapshot};
use barod::server::{DaemonConfig, DaemonServer};

struct BuildHost {
    sim: SimCollector,
    workers: Vec<ProcessSample>,
}

impl Collector for BuildHost {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let mut snapshot = self.sim.collect()?;
        snapshot.processes.clone_from(&self.workers);
        Ok(snapshot)
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proc_count = u32::try_from(env_usize("BARO_PROFILE_PROCS", 512))?;
    let mut workers = Vec::with_capacity(usize::try_from(proc_count).unwrap_or(512));
    for i in 0..proc_count {
        workers.push(ProcessSample {
            pid: Pid::new(1000 + i).ok_or("invalid worker PID")?,
            ppid: 1,
            name: Arc::from("worker"),
            cmdline: Arc::from("worker"),
            cwd: Some(Arc::from(format!("/src/work-{i}"))),
            session_tag: Some(Arc::from(format!("workload:build-{}", i / 4))),
            cpu_pct: NonNegF32::new(if i < 80 { 6.0 } else { 0.0 }),
            rss: Bytes(15_000_000),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        });
    }
    let mut host = BuildHost {
        sim: SimCollector::new(7),
        workers,
    };
    let mut config = DaemonConfig::default();
    let frame_count = env_usize("BARO_PROFILE_FRAMES", config.history_capacity.get());
    config.history_capacity = NonZeroUsize::new(frame_count).ok_or("non-zero frame count")?;
    let server = if std::env::var("BARO_PROFILE_MODE").as_deref() == Ok("preseed") {
        for _ in 0..frame_count {
            config.preseed.push(host.collect()?);
        }
        DaemonServer::spawn(host, config)?
    } else {
        DaemonServer::spawn_seeded(host, config, frame_count)?
    };
    #[cfg(unix)]
    {
        let path = std::env::args_os()
            .nth(1)
            .ok_or("supply a fresh Unix socket path")?;
        server
            .serve_unix(std::path::Path::new(&path))?
            .join()
            .map_err(|_| "daemon listener failed")?;
    }
    #[cfg(not(unix))]
    server
        .serve_tcp(&barod::server::default_tcp_addr())?
        .1
        .join()
        .map_err(|_| "daemon listener failed")?;
    Ok(())
}
