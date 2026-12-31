// REASON(2026-12-31): Integration tests spawn the local barod binary and verify OS signal flush & unit syntax.
#![allow(clippy::disallowed_types, clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baro_core::sizing::SizingWindow;
use barod::rollup_store::query_sizing_report;
use barod::service::{
    LAUNCHD_LABEL, WINDOWS_TASK_NAME, escape_systemd_exec_arg, escape_xml, reject_if_symlink,
    render_launchd_plist, render_systemd_unit, render_windows_task_xml, write_text_atomic_checked,
};

fn unique_tmp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let base = if Path::new("/var/tmp").is_dir() {
        Path::new("/var/tmp")
    } else {
        Path::new("/tmp")
    };
    let dir = base.join(format!(
        "barod-svc-test-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn systemd_unit_escaping_and_packaged_asset_match() {
    let simple = render_systemd_unit(Path::new("/usr/bin/barod")).expect("render simple");
    let asset_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/barod.service");
    let asset = fs::read_to_string(asset_path).expect("read packaging/barod.service");
    assert_eq!(simple, asset);
    assert!(simple.contains("NoNewPrivileges=yes\n"));
    assert!(simple.contains("UMask=0077\n"));
    assert!(simple.contains("TimeoutStopSec=15s\n"));

    let tricky = escape_systemd_exec_arg("/opt/my baro/$HOME/100%/\"quoted\"\\bin");
    assert_eq!(
        tricky,
        "\"/opt/my baro/$$HOME/100%%/\\\"quoted\\\"\\\\bin\""
    );
    let rendered = render_systemd_unit(Path::new("/opt/my baro/barod")).expect("render spaced");
    assert!(rendered.contains("ExecStart=\"/opt/my baro/barod\"\n"));
    assert!(render_systemd_unit(Path::new("/bad\npath/barod")).is_err());
}

#[test]
fn launchd_plist_and_windows_task_xml_escape_and_match_assets() {
    let plist = render_launchd_plist(
        Path::new("/Applications/Baro & Co.app/Contents/MacOS/barod"),
        Path::new("/Users/a<b>/Library/Logs/Baro/barod.log"),
    )
    .expect("render plist");
    assert!(plist.contains(LAUNCHD_LABEL));
    assert!(plist.contains("/Applications/Baro &amp; Co.app/Contents/MacOS/barod"));
    assert!(plist.contains("/Users/a&lt;b&gt;/Library/Logs/Baro/barod.log"));

    let plist_asset = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/com.github.mattpjohnston.barod.plist");
    let plist_disk = fs::read_to_string(plist_asset).expect("read plist asset");
    assert_eq!(
        plist_disk,
        render_launchd_plist(
            Path::new("/Applications/Baro.app/Contents/MacOS/barod"),
            Path::new("/dev/null"),
        )
        .expect("render reference plist")
    );

    let xml = render_windows_task_xml(
        Path::new(r"C:\Program Files\Baro & Tools\baro-gui.exe"),
        Some("--ensure-daemon"),
    )
    .expect("render windows task xml");
    assert!(xml.contains(WINDOWS_TASK_NAME));
    assert!(xml.contains("<LogonTrigger>"));
    assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
    assert!(xml.contains(r"C:\Program Files\Baro &amp; Tools\baro-gui.exe"));
    assert!(xml.contains("<Arguments>--ensure-daemon</Arguments>"));
    assert_eq!(
        escape_xml("a&b<c>d\"e'f"),
        "a&amp;b&lt;c&gt;d&quot;e&apos;f"
    );

    let xml_asset =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/barod-windows-task.xml");
    let xml_disk = fs::read_to_string(xml_asset).expect("read windows xml asset");
    assert_eq!(
        xml_disk,
        render_windows_task_xml(
            Path::new(r"%LOCALAPPDATA%\Programs\Baro\baro-gui.exe"),
            Some("--ensure-daemon"),
        )
        .expect("render reference windows xml")
    );
}

#[test]
fn atomic_write_supports_rollback_and_rejects_symlinks() {
    let dir = unique_tmp_dir("atomic");
    let target = dir.join("barod.service");

    let mut guard = write_text_atomic_checked(&target, "first\n", 0o644).expect("initial write");
    assert_eq!(fs::read_to_string(&target).expect("read"), "first\n");
    guard.restore();
    assert!(!target.exists(), "rollback removes newly created file");

    let committed = write_text_atomic_checked(&target, "v1\n", 0o644).expect("commit v1");
    committed.commit();
    assert_eq!(fs::read_to_string(&target).expect("read v1"), "v1\n");

    let overwritten = write_text_atomic_checked(&target, "v2\n", 0o644).expect("overwrite v2");
    assert_eq!(fs::read_to_string(&target).expect("read v2"), "v2\n");
    drop(overwritten);
    assert_eq!(
        fs::read_to_string(&target).expect("read rolled back"),
        "v1\n",
        "dropping uncommitted backup restores prior content"
    );

    #[cfg(unix)]
    {
        let link = dir.join("link.service");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(reject_if_symlink(&link).is_err());
        assert!(write_text_atomic_checked(&link, "evil\n", 0o644).is_err());
    }

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn systemd_analyze_accepts_rendered_unit_when_available() {
    let has_tool = Command::new("systemd-analyze")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has_tool {
        return;
    }
    let dir = unique_tmp_dir("analyze");
    let unit = dir.join("barod.service");
    let content = render_systemd_unit(Path::new("/bin/true")).expect("render unit");
    fs::write(&unit, content).expect("write unit");
    let out = Command::new("systemd-analyze")
        .args(["verify", "--user"])
        .arg(&unit)
        .output()
        .expect("run systemd-analyze");
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "systemd-analyze verify failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
fn spawn_and_sigterm_barod(sock: &Path, xdg_config: &Path, extra_args: &[&str]) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_barod"))
        .args([
            "--socket",
            sock.to_str().expect("utf8 sock"),
            "--tick-ms",
            "250",
        ])
        .args(extra_args)
        .env("XDG_CONFIG_HOME", xdg_config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn barod");

    let start = Instant::now();
    while !sock.exists() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "barod socket did not appear");
    std::thread::sleep(Duration::from_millis(700));

    let pid = rustix::process::Pid::from_raw(i32::try_from(child.id()).expect("pid i32"))
        .expect("nonzero pid");
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).expect("send SIGTERM");

    let wait_start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().expect("try_wait") {
            break st;
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(5),
            "barod did not exit cleanly after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(status.success(), "expected exit 0 on SIGTERM, got {status}");
    assert!(!sock.exists(), "socket should be removed on SIGTERM");
}

#[cfg(unix)]
#[test]
fn sigterm_flushes_rollup_store_and_cleans_socket_and_pid() {
    let dir = unique_tmp_dir("sigterm");
    let sock = dir.join("barod.sock");
    let db = dir.join("history.db");
    let pid_file = barod::server::pid_path_for_socket(&sock);
    let xdg_config = dir.join("config");
    fs::create_dir_all(&xdg_config).expect("mkdir config");

    spawn_and_sigterm_barod(
        &sock,
        &xdg_config,
        &["--rollup-db", db.to_str().expect("utf8 db"), "--demo"],
    );
    assert!(!pid_file.exists(), "pid file should be removed on SIGTERM");

    // `--demo` disables the rollup store in `main.rs`, so verify live telemetry flushes rows.
    let live_sock = dir.join("live.sock");
    let live_db = dir.join("live-history.db");
    spawn_and_sigterm_barod(
        &live_sock,
        &xdg_config,
        &["--rollup-db", live_db.to_str().expect("utf8 live db")],
    );
    assert!(live_db.is_file(), "live rollup DB should exist");

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let report = query_sizing_report(&live_db, SizingWindow::Hours48, None, now_ms)
        .expect("query flushed sizing report");
    assert!(
        report.bucket_count >= 1,
        "SIGTERM must flush at least one rollup bucket, got {}",
        report.bucket_count
    );

    let _ = fs::remove_dir_all(&dir);
}
