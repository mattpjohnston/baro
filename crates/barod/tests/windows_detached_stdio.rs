#![cfg(windows)]
//! Regression tests verifying detached Windows `barod` spawns do not inherit redirected stdio
//! handles (disk files or pipes) or stall caller wrappers while the daemon keeps running.

use std::fs;
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use barod::client::{
    local_auth_ready, spawn_detached_windows_command, stop_authenticated_local_tcp,
};
use barod::server::local_auth_path_for;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const DETACH_SOCKET_ENV: &str = "BARO_TEST_DETACH_SOCKET";
const READY_MARKER: &str = "detached-ready";
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create(tag: &str) -> io::Result<Self> {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("bwin_stdio_{tag}_{}_{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct AuthDaemonGuard {
    auth_path: PathBuf,
    active: bool,
}

impl Drop for AuthDaemonGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = stop_authenticated_local_tcp(&self.auth_path);
        }
    }
}

fn ps_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn wait_child_bounded(child: &mut Child, timeout: Duration, label: &str) -> TestResult<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{label} exceeded {timeout:?}").into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn open_exclusive_and_remove(path: &Path, expect_ready: bool) -> TestResult {
    // `share_mode(0)` fails with ERROR_SHARING_VIOLATION if detached `barod.exe` kept the handle open.
    let mut file = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(path)
        .map_err(|err| {
            format!(
                "{} still held open after launcher exited: {err}",
                path.display()
            )
        })?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    drop(file);
    if expect_ready {
        assert!(
            text.contains(READY_MARKER),
            "expected {READY_MARKER:?} in {}: {text:?}",
            path.display()
        );
    }
    fs::remove_file(path)?;
    Ok(())
}

fn read_pipe_with_timeout<R: Read + Send + 'static>(reader: R, label: &str) -> TestResult {
    let (tx, rx) = mpsc::channel();
    let _handle = thread::spawn(move || {
        let mut r = reader;
        let mut buf = String::new();
        let res = r.read_to_string(&mut buf).map(|_| buf);
        let _ = tx.send(res);
    });
    let content = rx
        .recv_timeout(CHECK_TIMEOUT)
        .map_err(|err| format!("{label} did not reach EOF within {CHECK_TIMEOUT:?}: {err}"))??;
    if label == "stdout" {
        assert!(
            content.contains(READY_MARKER),
            "expected {READY_MARKER:?} in piped stdout: {content:?}"
        );
    }
    Ok(())
}

#[test]
#[ignore = "re-exec helper invoked by detached_windows_child_* tests"]
fn launcher_helper() -> TestResult {
    let Some(raw_sock) = std::env::var_os(DETACH_SOCKET_ENV) else {
        return Ok(());
    };
    let sock = PathBuf::from(raw_sock);
    let auth_path = local_auth_path_for(&sock);
    // REASON(2026-12-29): Re-exec helper spawns the real built `barod.exe` binary with isolated args.
    #[expect(clippy::disallowed_types)]
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_barod"));
    cmd.args([
        "--demo",
        "--tick-ms",
        "1000",
        "--history-frames",
        "30",
        "--socket",
    ])
    .arg(&sock)
    .args(["--tcp", "127.0.0.1:0"]);
    let _child = spawn_detached_windows_command(&mut cmd)?;

    let deadline = Instant::now() + Duration::from_secs(10);
    while !local_auth_ready(&auth_path) {
        if Instant::now() >= deadline {
            return Err(format!(
                "detached barod did not become ready at {} within 10s",
                auth_path.display()
            )
            .into());
        }
        thread::sleep(Duration::from_millis(25));
    }

    let mut stdout = io::stdout();
    writeln!(stdout, "{READY_MARKER}")?;
    stdout.flush()?;
    io::stderr().flush()?;
    Ok(())
}

#[test]
fn detached_windows_child_releases_redirected_disk_files() -> TestResult {
    let dir = TempDirGuard::create("disk")?;
    let sock = dir.path().join("barod.sock");
    let auth_path = local_auth_path_for(&sock);
    let mut guard = AuthDaemonGuard {
        auth_path: auth_path.clone(),
        active: true,
    };

    let out_path = dir.path().join("disk.out");
    let err_path = dir.path().join("disk.err");
    let out_file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .share_mode(0)
        .open(&out_path)?;
    let err_file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .share_mode(0)
        .open(&err_path)?;

    let exe = std::env::current_exe()?;
    // REASON(2026-12-29): Re-executes this test binary with disk-file redirected stdio.
    #[expect(clippy::disallowed_types)]
    let mut child = std::process::Command::new(exe)
        .args(["--exact", "launcher_helper", "--ignored", "--nocapture"])
        .env(DETACH_SOCKET_ENV, &sock)
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .spawn()?;
    let status = wait_child_bounded(&mut child, CHECK_TIMEOUT, "disk launcher")?;
    assert_eq!(status.code(), Some(0), "disk launcher exited {status:?}");
    assert!(
        local_auth_ready(&auth_path),
        "detached barod stopped before exclusive disk-file check"
    );

    open_exclusive_and_remove(&out_path, true)?;
    open_exclusive_and_remove(&err_path, false)?;

    stop_authenticated_local_tcp(&auth_path)?;
    guard.active = false;
    Ok(())
}

#[test]
fn detached_windows_child_releases_redirected_pipes() -> TestResult {
    let dir = TempDirGuard::create("pipe")?;
    let sock = dir.path().join("barod.sock");
    let auth_path = local_auth_path_for(&sock);
    let mut guard = AuthDaemonGuard {
        auth_path: auth_path.clone(),
        active: true,
    };

    let exe = std::env::current_exe()?;
    // REASON(2026-12-29): Re-executes this test binary with piped stdio.
    #[expect(clippy::disallowed_types)]
    let mut child = std::process::Command::new(exe)
        .args(["--exact", "launcher_helper", "--ignored", "--nocapture"])
        .env(DETACH_SOCKET_ENV, &sock)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().ok_or("missing piped stdout")?;
    let stderr = child.stderr.take().ok_or("missing piped stderr")?;
    read_pipe_with_timeout(stdout, "stdout")?;
    read_pipe_with_timeout(stderr, "stderr")?;
    let status = wait_child_bounded(&mut child, CHECK_TIMEOUT, "pipe launcher")?;
    assert_eq!(status.code(), Some(0), "pipe launcher exited {status:?}");
    assert!(
        local_auth_ready(&auth_path),
        "detached barod stopped before pipe EOF check completed"
    );

    stop_authenticated_local_tcp(&auth_path)?;
    guard.active = false;
    Ok(())
}

#[test]
fn detached_windows_child_releases_powershell_start_process_files() -> TestResult {
    let dir = TempDirGuard::create("ps")?;
    let sock = dir.path().join("barod.sock");
    let auth_path = local_auth_path_for(&sock);
    let mut guard = AuthDaemonGuard {
        auth_path: auth_path.clone(),
        active: true,
    };

    let exe = std::env::current_exe()?;
    let out_path = dir.path().join("ps.out");
    let err_path = dir.path().join("ps.err");
    let ps_host_err_path = dir.path().join("ps-host.err");
    let ps_host_err_file = fs::File::create(&ps_host_err_path)?;
    let script = format!(
        "$p = Start-Process -FilePath {} -ArgumentList '--exact','launcher_helper','--ignored','--nocapture' -NoNewWindow -PassThru -RedirectStandardOutput {} -RedirectStandardError {}; $null = $p.Handle; if (-not $p.WaitForExit(15000)) {{ exit 124 }}; $p.Refresh(); exit $p.ExitCode",
        ps_single_quote(&exe.to_string_lossy()),
        ps_single_quote(&out_path.to_string_lossy()),
        ps_single_quote(&err_path.to_string_lossy()),
    );
    // REASON(2026-12-29): Black-box regression check invokes PowerShell `Start-Process -PassThru -RedirectStandardOutput`.
    #[expect(clippy::disallowed_types)]
    let mut child = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .env(DETACH_SOCKET_ENV, &sock)
        .stdout(Stdio::null())
        .stderr(Stdio::from(ps_host_err_file))
        .spawn()?;
    let wait_res = wait_child_bounded(
        &mut child,
        CHECK_TIMEOUT,
        "PowerShell Start-Process -PassThru",
    );
    let stderr_note = fs::read_to_string(&ps_host_err_path).unwrap_or_default();
    let status = match wait_res {
        Ok(status) => status,
        Err(err) => return Err(format!("{err} (stderr={stderr_note:?})").into()),
    };
    assert_eq!(
        status.code(),
        Some(0),
        "PowerShell Start-Process -PassThru exited {status:?} (stderr={stderr_note:?})"
    );
    assert!(
        local_auth_ready(&auth_path),
        "detached barod stopped before PowerShell exclusive disk-file check"
    );
    open_exclusive_and_remove(&out_path, true)?;
    open_exclusive_and_remove(&err_path, false)?;

    stop_authenticated_local_tcp(&auth_path)?;
    guard.active = false;
    Ok(())
}

#[test]
fn detached_windows_child_releases_cmd_redirected_files() -> TestResult {
    let dir = TempDirGuard::create("cmd")?;
    let sock = dir.path().join("barod.sock");
    let auth_path = local_auth_path_for(&sock);
    let mut guard = AuthDaemonGuard {
        auth_path: auth_path.clone(),
        active: true,
    };

    let exe = std::env::current_exe()?;
    let out_path = dir.path().join("cmd.out");
    let err_path = dir.path().join("cmd.err");
    let script_path = dir.path().join("run.cmd");
    let escape_pct = |path: &Path| path.to_string_lossy().replace('%', "%%");
    let script = format!(
        "@echo off\r\n\"{}\" --exact launcher_helper --ignored --nocapture > \"{}\" 2> \"{}\"\r\n",
        escape_pct(&exe),
        escape_pct(&out_path),
        escape_pct(&err_path),
    );
    fs::write(&script_path, script)?;

    // REASON(2026-12-29): Black-box regression check verifies `cmd.exe` file redirection releases handles.
    #[expect(clippy::disallowed_types)]
    let mut child = std::process::Command::new("cmd.exe")
        .args(["/D", "/C"])
        .arg(&script_path)
        .env(DETACH_SOCKET_ENV, &sock)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let status = wait_child_bounded(&mut child, CHECK_TIMEOUT, "cmd.exe redirection")?;
    assert_eq!(
        status.code(),
        Some(0),
        "cmd.exe redirection exited {status:?}"
    );
    assert!(
        local_auth_ready(&auth_path),
        "detached barod stopped before cmd.exe exclusive disk-file check"
    );
    open_exclusive_and_remove(&out_path, true)?;
    open_exclusive_and_remove(&err_path, false)?;

    stop_authenticated_local_tcp(&auth_path)?;
    guard.active = false;
    Ok(())
}
