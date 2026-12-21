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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut workers = Vec::new();
    for i in 0..512 {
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
    for _ in 0..config.history_capacity.get() {
        config.preseed.push(host.collect()?);
    }
    let server = DaemonServer::spawn(host, config)?;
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
