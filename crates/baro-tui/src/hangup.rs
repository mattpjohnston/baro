//! Quits `baro` when its terminal closes.
//!
//! Normally the kernel sends SIGHUP, but only to the terminal's own session. Without that signal,
//! crossterm 0.29 retries the failed or empty read forever inside `event::poll`, so the UI loop never gets
//! the chance to notice and the process uses a whole CPU core. A separate thread has to end it.

use std::fs::File;
use std::io::{self, IsTerminal};
use std::os::fd::{AsFd, OwnedFd};
use std::thread;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::{Signal, getpid, kill_process};

pub(crate) fn quit_when_terminal_closes() -> io::Result<()> {
    let stdin = io::stdin();
    let tty: OwnedFd = if stdin.is_terminal() {
        stdin.as_fd().try_clone_to_owned()?
    } else {
        File::open("/dev/tty")?.into()
    };
    thread::Builder::new()
        .name(String::from("terminal-watch"))
        .spawn(move || {
            if wait_for_hangup(&tty) {
                // SIGTERM rather than SIGHUP, which `nohup` makes the process ignore.
                let _ = kill_process(getpid(), Signal::TERM);
            }
        })?;
    Ok(())
}

/// Blocks until the terminal closes. Returns `false` if the platform can't watch it.
fn wait_for_hangup(tty: &OwnedFd) -> bool {
    // On macOS, a key press uses up the wait and a later hang-up goes unreported, so keep asking.
    let recheck = Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    loop {
        // Linux always reports a hang-up, but macOS only does if asked.
        let mut watched = PollFd::new(tty, PollFlags::HUP);
        match poll(std::slice::from_mut(&mut watched), Some(&recheck)) {
            Ok(0) | Err(Errno::INTR) => {}
            Ok(_) => return watched.revents().contains(PollFlags::HUP),
            Err(_) => return false,
        }
    }
}
