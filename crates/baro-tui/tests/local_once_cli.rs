#![forbid(unsafe_code)]

#[cfg(unix)]
mod unix_tests {
    use std::fs;
    use std::io::{self, ErrorKind};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::process::{Command, Output};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use baro_core::collector::{CollectError, Collector};
    use baro_core::fleet::epoch_ms_now;
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_core::types::{HostId, SystemSnapshot};
    use barod::server::{DaemonConfig, DaemonServer};
    use rustix::io::{Errno, ioctl_fionbio};
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType};
    use serde_json::Value;

    static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new(tag: &str) -> io::Result<Self> {
            let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("lo-{tag}-{}-{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }

        // REASON(2026-12-30): Black-box CLI regression test drives the real built `baro` binary.
        #[expect(clippy::disallowed_types)]
        fn run_ok(&self, args: &[&str]) -> io::Result<Output> {
            let out = Command::new(env!("CARGO_BIN_EXE_baro"))
                .env("HOME", &self.0)
                .env("XDG_RUNTIME_DIR", &self.0)
                .env("XDG_CONFIG_HOME", self.0.join("config"))
                .env("XDG_CACHE_HOME", self.0.join("cache"))
                .env("XDG_DATA_HOME", self.0.join("data"))
                .env("BARO_HOSTS_PATH", self.0.join("hosts.json"))
                .env("BARO_LENSES_PATH", self.0.join("lenses.json"))
                .env("NO_COLOR", "1")
                .args(args)
                .output()?;
            assert!(
                out.status.success(),
                "{args:?} exit={:?} stderr={}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.stderr.is_empty(),
                "{args:?} unexpected stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(out)
        }

        fn run_json(&self, args: &[&str]) -> Result<Value, Box<dyn std::error::Error>> {
            let out = self.run_ok(args)?;
            Ok(serde_json::from_slice(&out.stdout)?)
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct StalledListener {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl StalledListener {
        fn spawn(path: &std::path::Path) -> io::Result<Self> {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let listener = UnixListener::bind(path)?;
            listener.set_nonblocking(true)?;
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                let mut held = Vec::new();
                while !worker_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => held.push(stream),
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            Ok(Self {
                stop,
                handle: Some(handle),
            })
        }
    }

    impl Drop for StalledListener {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn local_once_reuses_live_local_daemon_without_host_flag()
    -> Result<(), Box<dyn std::error::Error>> {
        let sb = Sandbox::new("live")?;
        let live_snap = native_like_snapshot("live-daemon", epoch_ms_now())?;
        let expected_ts = live_snap.timestamp_ms;
        let server = DaemonServer::spawn(
            FailingCollector,
            DaemonConfig {
                tick_ms: 60_000,
                preseed: vec![live_snap],
                ..DaemonConfig::default()
            },
        )?;
        let _listener = server.serve_unix(&sb.0.join("baro/barod.sock"))?;

        for args in [
            &["--once", "--json"][..],
            &["--no-autostart", "--once", "--json"][..],
        ] {
            let doc = sb.run_json(args)?;
            assert_eq!(
                doc.pointer("/host/id").and_then(Value::as_str),
                Some("live-daemon")
            );
            assert_eq!(
                doc.get("timestamp_ms").and_then(Value::as_u64),
                Some(expected_ts)
            );
        }

        let text_out = sb.run_ok(&["--once"])?;
        let text = String::from_utf8(text_out.stdout)?;
        assert!(
            text.contains("live-daemon"),
            "unexpected text output: {text}"
        );

        let dbg = sb.run_json(&["--debug-state"])?;
        assert_eq!(
            dbg.pointer("/active_host").and_then(Value::as_str),
            Some("live-daemon")
        );
        Ok(())
    }

    #[test]
    fn local_once_falls_back_to_native_without_autostarting_daemon()
    -> Result<(), Box<dyn std::error::Error>> {
        let sb = Sandbox::new("cold")?;
        let doc = sb.run_json(&["--once", "--json"])?;
        assert!(
            doc.pointer("/host/id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        );
        assert!(
            doc.get("processes")
                .and_then(Value::as_array)
                .is_some_and(|procs| !procs.is_empty())
        );
        assert!(!sb.0.join("baro/barod.sock").exists());
        assert!(!sb.0.join("baro/barod.pid").exists());
        Ok(())
    }

    #[test]
    fn local_once_falls_back_promptly_when_local_daemon_stalls()
    -> Result<(), Box<dyn std::error::Error>> {
        let sb = Sandbox::new("stal")?;
        let _stalled = StalledListener::spawn(&sb.0.join("baro/barod.sock"))?;
        let start = Instant::now();
        let doc = sb.run_json(&["--once", "--json"])?;
        let elapsed = start.elapsed();
        assert!(
            doc.pointer("/host/id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "stalled daemon fallback took {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn local_once_falls_back_when_local_socket_is_stale() -> Result<(), Box<dyn std::error::Error>>
    {
        let sb = Sandbox::new("dead")?;
        let sock_path = sb.0.join("baro/barod.sock");
        fs::create_dir_all(sock_path.parent().ok_or("missing socket parent")?)?;
        let listener = UnixListener::bind(&sock_path)?;
        drop(listener);
        assert!(sock_path.exists());

        let doc = sb.run_json(&["--once", "--json"])?;
        assert!(
            doc.pointer("/host/id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        );
        Ok(())
    }

    #[test]
    fn local_once_falls_back_promptly_on_saturated_unix_backlog()
    -> Result<(), Box<dyn std::error::Error>> {
        let sb = Sandbox::new("bklg")?;
        let sock_path = sb.0.join("baro/barod.sock");
        fs::create_dir_all(sock_path.parent().ok_or("missing socket parent")?)?;

        let listener = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
        let addr = SocketAddrUnix::new(&sock_path)?;
        rustix::net::bind(&listener, &addr)?;
        rustix::net::listen(&listener, 1)?;

        let mut held = Vec::new();
        let mut saturated = false;
        for _ in 0..32 {
            let client = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
            ioctl_fionbio(&client, true)?;
            match rustix::net::connect(&client, &addr) {
                Ok(()) => held.push(client),
                Err(Errno::AGAIN | Errno::CONNREFUSED) => {
                    saturated = true;
                    break;
                }
                Err(err) => return Err(err.into()),
            }
        }
        assert!(
            saturated,
            "expected backlog=1 Unix listener to saturate before running baro"
        );

        let start = Instant::now();
        let doc = sb.run_json(&["--once", "--json"])?;
        let elapsed = start.elapsed();

        drop(held);
        drop(listener);

        assert!(
            doc.pointer("/host/id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "saturated backlog fallback took {elapsed:?}"
        );
        Ok(())
    }

    struct FailingCollector;

    impl Collector for FailingCollector {
        fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
            Err(CollectError::Io(String::from("collector stalled")))
        }
    }

    fn native_like_snapshot(
        host: &str,
        timestamp_ms: u64,
    ) -> Result<SystemSnapshot, Box<dyn std::error::Error>> {
        let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
        let mut snap = sim
            .preseed_history(1)
            .into_iter()
            .next()
            .ok_or("missing base snapshot")?;
        snap.host.id = HostId::new(host)?;
        snap.host.hardware_summary = String::from("Test CPU · 8C");
        snap.timestamp_ms = timestamp_ms;
        Ok(snap)
    }

    #[test]
    fn local_once_rejects_stale_and_simulated_daemon_snapshots()
    -> Result<(), Box<dyn std::error::Error>> {
        let stale_sb = Sandbox::new("stle")?;
        let stale_snap =
            native_like_snapshot("stale-daemon", epoch_ms_now().saturating_sub(60_000))?;
        let stale_server = DaemonServer::spawn(
            FailingCollector,
            DaemonConfig {
                tick_ms: 1_000,
                preseed: vec![stale_snap],
                ..DaemonConfig::default()
            },
        )?;
        let _stale_listener = stale_server.serve_unix(&stale_sb.0.join("baro/barod.sock"))?;
        let stale_doc = stale_sb.run_json(&["--once", "--json"])?;
        assert_ne!(
            stale_doc.pointer("/host/id").and_then(Value::as_str),
            Some("stale-daemon")
        );

        let demo_sb = Sandbox::new("demo")?;
        let demo_sock = demo_sb.0.join("baro/barod.sock");
        let demo_server = DaemonServer::spawn(
            SimCollector::with_scenario(7, SimScenario::MlDataloader),
            DaemonConfig {
                tick_ms: 60_000,
                ..DaemonConfig::default()
            },
        )?;
        let _demo_listener = demo_server.serve_unix(&demo_sock)?;
        let plain_doc = demo_sb.run_json(&["--once", "--json"])?;
        assert_ne!(
            plain_doc.pointer("/host/id").and_then(Value::as_str),
            Some("linux-ml")
        );
        let host_uri = format!("unix://{}", demo_sock.display());
        let explicit_doc = demo_sb.run_json(&["-S", &host_uri, "--once", "--json"])?;
        assert_eq!(
            explicit_doc.pointer("/host/id").and_then(Value::as_str),
            Some("linux-ml")
        );
        Ok(())
    }
}
