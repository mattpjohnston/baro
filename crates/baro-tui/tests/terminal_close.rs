#![cfg(unix)]

//! Closing the terminal must end `baro` even when no SIGHUP arrives.

const PTY_DRIVER: &str = r#"
import atexit, fcntl, os, pty, select, struct, subprocess, sys, termios, time

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 22, 58, 0, 0))
# Not a session leader, so closing the terminal sends no SIGHUP.
proc = subprocess.Popen(sys.argv[1:], stdin=slave, stdout=slave, stderr=slave, preexec_fn=os.setpgrp)
atexit.register(proc.kill)
os.close(slave)

def wait_for(text):
    screen = bytearray()
    deadline = time.monotonic() + 10
    while text not in screen:
        left = deadline - time.monotonic()
        if left <= 0 or not select.select([master], [], [], left)[0]:
            sys.exit(f"baro never showed {text!r}")
        chunk = os.read(master, 4096)
        if not chunk:
            sys.exit("baro closed the terminal early")
        screen.extend(chunk)

wait_for(b"Quit")
# Opening settings proves that baro is reading input before the terminal closes.
os.write(master, b",")
wait_for(b"read-only")
if proc.poll() is not None:
    sys.exit(f"baro exited early with {proc.returncode}")

os.close(master)
try:
    proc.wait(timeout=5)
except subprocess.TimeoutExpired:
    sys.exit("baro was still running 5s after its terminal closed")
"#;

// REASON(2026-12-26): Drives the real `baro` binary on a PTY that closes, which no in-process test can do.
#[expect(clippy::disallowed_types)]
fn assert_quits_when_terminal_closes(mode: &str) -> std::io::Result<()> {
    let home = std::env::temp_dir().join(format!("baro-close{mode}-{}", std::process::id()));
    std::fs::create_dir_all(&home)?;
    let output = std::process::Command::new("python3")
        .args(["-c", PTY_DRIVER, env!("CARGO_BIN_EXE_baro"), mode])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("XDG_RUNTIME_DIR", &home)
        .env("BARO_HOSTS_PATH", home.join("hosts.json"))
        .env("BARO_LENSES_PATH", home.join("lenses.json"))
        .env("TERM", "xterm-256color")
        .output();
    let _ = std::fs::remove_dir_all(&home);
    let output = output?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn closing_the_terminal_quits_the_single_host_view() -> std::io::Result<()> {
    assert_quits_when_terminal_closes("--demo")
}

#[test]
fn closing_the_terminal_quits_the_multi_host_view() -> std::io::Result<()> {
    assert_quits_when_terminal_closes("--demo-multi-host")
}

const OFFLINE_REPORT_PTY_DRIVER: &str = r#"
import atexit, fcntl, os, pty, select, struct, subprocess, sys, termios, time

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 22, 58, 0, 0))
# Not a session leader, so closing the terminal sends no SIGHUP.
proc = subprocess.Popen(sys.argv[1:], stdin=slave, stdout=slave, stderr=slave, preexec_fn=os.setpgrp)
atexit.register(proc.kill)
os.close(slave)

screen = bytearray()
deadline = time.monotonic() + 10
while b"Redacted incident report" not in screen:
    left = deadline - time.monotonic()
    if left <= 0 or not select.select([master], [], [], left)[0]:
        sys.exit("baro never showed offline report")
    chunk = os.read(master, 4096)
    if not chunk:
        sys.exit("baro closed the terminal early")
    screen.extend(chunk)

if proc.poll() is not None:
    sys.exit(f"baro exited early with {proc.returncode}")

os.close(master)
try:
    proc.wait(timeout=5)
except subprocess.TimeoutExpired:
    sys.exit("baro was still running 5s after its terminal closed")
"#;

#[test]
// REASON(2026-12-27): Drives the real `baro` binary on a PTY that closes for `--open-report`.
#[expect(clippy::disallowed_types)]
fn closing_the_terminal_quits_the_offline_report_view() -> std::io::Result<()> {
    let home = std::env::temp_dir().join(format!("baro-close-report-{}", std::process::id()));
    std::fs::create_dir_all(&home)?;
    let report = home.join("report.json");
    let export = std::process::Command::new(env!("CARGO_BIN_EXE_baro"))
        .args(["report", "export", "--demo", "--output"])
        .arg(&report)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("XDG_RUNTIME_DIR", &home)
        .output()?;
    assert!(
        export.status.success(),
        "report export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    let output = std::process::Command::new("python3")
        .args([
            "-c",
            OFFLINE_REPORT_PTY_DRIVER,
            env!("CARGO_BIN_EXE_baro"),
            "--open-report",
        ])
        .arg(&report)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("XDG_RUNTIME_DIR", &home)
        .env("BARO_HOSTS_PATH", home.join("hosts.json"))
        .env("BARO_LENSES_PATH", home.join("lenses.json"))
        .env("TERM", "xterm-256color")
        .output();
    let _ = std::fs::remove_dir_all(&home);
    let output = output?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
