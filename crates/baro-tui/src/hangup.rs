//! Quits `baro` when its terminal closes.
//!
//! Normally the kernel sends SIGHUP, but only to the terminal's own session. Without that signal,
//! crossterm 0.29 retries the failed or empty read forever inside `event::poll`, so the UI loop never gets
//! the chance to notice and the process uses a whole CPU core. A separate thread has to end it.

use std::fs::File;
use std::io::{self, IsTerminal};
use std::os::fd::{AsFd, OwnedFd};
use std::thread;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, poll};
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
    loop {
        // Linux always reports a hang-up, but macOS only watches the terminal if asked for it.
        let mut watched = PollFd::new(tty, PollFlags::HUP);
        match poll(std::slice::from_mut(&mut watched), None) {
            Ok(_) if watched.revents().contains(PollFlags::HUP) => return true,
            // macOS can also wake for typing, until the UI has read it.
            Ok(_) if watched.revents().is_empty() => thread::sleep(Duration::from_millis(50)),
            Err(Errno::INTR) => {}
            Ok(_) | Err(_) => return false,
        }
    }
}
