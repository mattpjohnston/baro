#![cfg(unix)]

//! Closing the terminal must end `baro` even when no SIGHUP arrives.

struct DirCleanup(std::path::PathBuf);

impl Drop for DirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const PTY_DRIVER: &str = r#"
import fcntl, os, pty, select, signal, struct, subprocess, sys, termios, time

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 22, 58, 0, 0))
# Detach from any inherited caller /dev/tty AFTER openpty() so neither this harness
# nor baro inherits a controlling terminal, while baro runs in its own non-session-leader pgrp.
if os.getpgid(0) != os.getpid():
    os.setsid()

proc = None
try:
    # Not a session leader, so closing the terminal sends no SIGHUP.
    proc = subprocess.Popen(sys.argv[1:], stdin=slave, stdout=slave, stderr=slave, preexec_fn=os.setpgrp)
    os.close(slave)
    slave = None

    if os.getpgid(proc.pid) != proc.pid or os.getsid(proc.pid) == proc.pid:
        sys.exit(
            f"expected non-session-leader pgrp (pid={proc.pid}, pgid={os.getpgid(proc.pid)}, sid={os.getsid(proc.pid)})"
        )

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
    master = None
    try:
        rc = proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        sys.exit("baro was still running 5s after its terminal closed")
    if rc != -signal.SIGTERM:
        sys.exit(f"expected SIGTERM from hangup watcher, got {rc}")
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait(timeout=5)
    for fd in (slave, master):
        if fd is not None:
            try:
                os.close(fd)
            except OSError:
                pass
"#;

// REASON(2026-12-26): Drives the real `baro` binary on a PTY that closes, which no in-process test can do.
#[expect(clippy::disallowed_types)]
fn assert_quits_when_terminal_closes(mode: &str) -> std::io::Result<()> {
    let home = std::env::temp_dir().join(format!("baro-close{mode}-{}", std::process::id()));
    std::fs::create_dir_all(&home)?;
    let _cleanup = DirCleanup(home.clone());
    let output = std::process::Command::new("python3")
        .args(["-c", PTY_DRIVER, env!("CARGO_BIN_EXE_baro"), mode])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("XDG_RUNTIME_DIR", &home)
        .env("BARO_HOSTS_PATH", home.join("hosts.json"))
        .env("BARO_LENSES_PATH", home.join("lenses.json"))
        .env("TERM", "xterm-256color")
        .output()?;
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
import codecs, fcntl, os, pty, re, select, signal, struct, subprocess, sys, termios, time

ROWS, COLS = 22, 58
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
# Detach from any inherited caller /dev/tty AFTER openpty() so crossterm queries stdout
# (58x22) instead of the caller's terminal, while baro stays a non-session-leader.
if os.getpgid(0) != os.getpid():
    os.setsid()

proc = None
try:
    # Not a session leader, so closing the terminal sends no SIGHUP.
    proc = subprocess.Popen(sys.argv[1:], stdin=slave, stdout=slave, stderr=slave, preexec_fn=os.setpgrp)
    os.close(slave)
    slave = None

    if os.getpgid(proc.pid) != proc.pid or os.getsid(proc.pid) == proc.pid:
        sys.exit(
            f"expected non-session-leader pgrp (pid={proc.pid}, pgid={os.getpgid(proc.pid)}, sid={os.getsid(proc.pid)})"
        )

    grid = [[" "] * COLS for _ in range(ROWS)]
    row = col = 0
    frame_count = 0
    pending = ""
    decoder = codecs.getincrementaldecoder("utf-8")("replace")
    TOKEN = re.compile(r"\x1b\[([0-9;?]*)([A-Za-z])|\x1b[^\[]|\x1b\[[0-9;?]*$|\x1b$|(.)", re.S)

    def feed(chunk):
        global row, col, frame_count, pending
        text, pending = pending + decoder.decode(chunk), ""
        for token in TOKEN.finditer(text):
            args, command, char = token.groups()
            if command == "H":
                parts = (args or "1;1").split(";")
                row = max(0, int(parts[0] or "1") - 1)
                col = max(0, int(parts[1] if len(parts) > 1 and parts[1] else "1") - 1)
            elif command == "J":
                mode_j = int((args or "0").split(";")[0] or "0")
                if mode_j == 0:
                    if row < ROWS:
                        for c in range(min(col, COLS), COLS):
                            grid[row][c] = " "
                    for r in range(row + 1, ROWS):
                        grid[r][:] = [" "] * COLS
                elif mode_j == 1:
                    for r in range(0, min(row, ROWS)):
                        grid[r][:] = [" "] * COLS
                    if row < ROWS:
                        for c in range(0, min(col + 1, COLS)):
                            grid[row][c] = " "
                elif mode_j in (2, 3):
                    for line in grid:
                        line[:] = [" "] * COLS
            elif command == "K":
                mode_k = int((args or "0").split(";")[0] or "0")
                if row < ROWS:
                    if mode_k == 0:
                        for c in range(min(col, COLS), COLS):
                            grid[row][c] = " "
                    elif mode_k == 1:
                        for c in range(0, min(col + 1, COLS)):
                            grid[row][c] = " "
                    elif mode_k == 2:
                        grid[row][:] = [" "] * COLS
            elif command == "C":
                col += int((args or "1").split(";")[0] or "1")
            elif command == "l" and args == "?25":
                frame_count += 1
            elif char is not None:
                if row < ROWS and col < COLS and char.isprintable():
                    grid[row][col] = char
                    col += 1
            elif command is None and token.end() == len(text):
                pending = token.group()

    def screen():
        return "\n".join("".join(line) for line in grid)

    def pump(timeout=0.05):
        r, _, _ = select.select([master], [], [], timeout)
        if not r:
            return False
        chunk = os.read(master, 4096)
        if not chunk:
            sys.exit("baro closed the terminal early")
        feed(chunk)
        return True

    def drain_bounded(timeout=0.5):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if not pump(min(0.05, max(0.0, deadline - time.monotonic()))):
                return

    deadline = time.monotonic() + 10.0
    while ("Redacted incident report" not in screen()) or frame_count == 0:
        if time.monotonic() > deadline:
            sys.exit(f"baro never completed initial offline report frame:\n{screen()}")
        pump(0.05)
    drain_bounded(0.2)
    if "Replay provenance" in screen():
        sys.exit(f"expected Replay provenance below initial 58x22 fold:\n{screen()}")

    # Send PageDown one step at a time, waiting for both a screen update and Ratatui's
    # end-of-draw cursor-hide marker (`ESC[?25l`) so no pending draw remains before closing master.
    for _ in range(10):
        if "Replay provenance" in screen():
            break
        before_screen = screen()
        before_frames = frame_count
        os.write(master, b"\x1b[6~")
        step_deadline = time.monotonic() + 5.0
        while frame_count <= before_frames or screen() == before_screen:
            if time.monotonic() > step_deadline:
                sys.exit(f"PageDown did not complete redraw of offline report:\n{screen()}")
            pump(0.05)
        drain_bounded(0.2)

    if "Replay provenance" not in screen():
        sys.exit(f"Replay provenance never appeared after PageDown:\n{screen()}")
    if proc.poll() is not None:
        sys.exit(f"baro exited early with {proc.returncode}")

    os.close(master)
    master = None
    try:
        rc = proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        sys.exit("baro was still running 5s after its terminal closed")
    if rc != -signal.SIGTERM:
        sys.exit(f"expected SIGTERM from hangup watcher, got {rc}")
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait(timeout=5)
    for fd in (slave, master):
        if fd is not None:
            try:
                os.close(fd)
            except OSError:
                pass
"#;

#[test]
// REASON(2026-12-27): Drives the real `baro` binary on a PTY that closes for `--open-report`.
#[expect(clippy::disallowed_types)]
fn closing_the_terminal_quits_the_offline_report_view() -> std::io::Result<()> {
    let home = std::env::temp_dir().join(format!("baro-close-report-{}", std::process::id()));
    std::fs::create_dir_all(&home)?;
    let _cleanup = DirCleanup(home.clone());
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
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
