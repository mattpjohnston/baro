use std::fs;
use std::io;
use std::path::PathBuf;

use baro_core::settings::DaemonSettings;
use barod::settings::{load, save};

struct Sandbox(PathBuf);

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn local_settings_reject_stale_updates_and_preserve_invalid_files()
-> Result<(), Box<dyn std::error::Error>> {
    let root = Sandbox(std::env::temp_dir().join(format!("baro-settings-{}", std::process::id())));
    let path = root.0.join("daemon.json");
    let first = load(&path)?;
    let second = load(&path)?;
    assert_eq!((first.tick_ms(), first.history_frames()), (1000, 900));
    assert!(!path.exists());
    let edited = DaemonSettings::new(500, 60)?;
    save(&path, first, edited)?;
    assert_eq!(load(&path)?.retention_ms(), 30_000);
    let conflict = save(&path, second, DaemonSettings::new(250, 90)?);
    assert_eq!(
        conflict.err().map(|e| e.kind()),
        Some(io::ErrorKind::WouldBlock)
    );
    assert_eq!(load(&path)?, edited);
    save(&path, edited, DaemonSettings::default())?;
    assert_eq!(load(&path)?, first);

    for invalid in [
        r#"{"tick_ms":49,"history_frames":100}"#,
        r#"{"tick_ms":50,"history_frames":0}"#,
        r#"{"tick_ms":50,"history_frames":1,"tcp":"localhost"}"#,
        "{",
    ] {
        fs::write(&path, invalid)?;
        assert!(load(&path).is_err());
        assert!(save(&path, first, edited).is_err());
        assert_eq!(fs::read_to_string(&path)?, invalid);
    }
    Ok(())
}

#[test]
// REASON(2026-12-18): The real daemon's handshake reports the effective launch settings.
#[expect(clippy::disallowed_types)]
fn daemon_launch_flags_override_one_setting_for_one_run() -> Result<(), Box<dyn std::error::Error>>
{
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use baro_core::protocol::{
        ClientRequest, PROTOCOL_VERSION, ServerMessage, read_frame_bounded, write_frame,
    };

    let root = Sandbox(std::env::temp_dir().join(format!("baro-launch-{}", std::process::id())));
    let path = root.0.join("baro/daemon.json");
    let saved = DaemonSettings::new(500, 8)?;
    save(&path, DaemonSettings::default(), saved)?;
    let original = fs::read(&path)?;
    for (flags, expected) in [
        (&["--tick-ms", "250"][..], (250, 8)),
        (&["--history-frames", "2"][..], (500, 2)),
        (&[][..], (500, 8)),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_barod"))
            .env("XDG_CONFIG_HOME", &root.0)
            .args(["--demo", "--stdio"])
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().ok_or("missing stdin")?;
        write_frame(
            &mut input,
            &ClientRequest::RequestBackfill {
                protocol_version: PROTOCOL_VERSION,
                since_ts_ms: Some(u64::MAX),
            },
        )?;
        drop(input);
        let output = child.wait_with_output()?;
        assert!(output.status.success());
        let hello: Option<ServerMessage> =
            read_frame_bounded(&mut output.stdout.as_slice(), Duration::from_secs(2), None)?;
        let Some(ServerMessage::Hello {
            tick_ms,
            history_capacity,
            history_len,
            ..
        }) = hello
        else {
            return Err("expected daemon Hello".into());
        };
        assert_eq!((tick_ms, history_capacity), expected);
        assert_eq!(history_len, history_capacity);
        assert_eq!(fs::read(&path)?, original);
    }
    for (args, reason) in [
        (["--tick-ms", "49"], "sampling interval"),
        (["--history-frames", "0"], "history capacity"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_barod"))
            .env("XDG_CONFIG_HOME", &root.0)
            .args(["--demo", "--stdio"])
            .args(args)
            .output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
        assert_eq!(fs::read(&path)?, original);
    }
    fs::write(&path, "{broken")?;
    for (flags, succeeds) in [
        (&["--tick-ms", "200"][..], false),
        (&["--tick-ms", "200", "--history-frames", "30"][..], true),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_barod"))
            .env("XDG_CONFIG_HOME", &root.0)
            .args(["--demo", "--stdio"])
            .args(flags)
            .output()?;
        assert_eq!(output.status.success(), succeeds);
        if !succeeds {
            assert!(String::from_utf8_lossy(&output.stderr).contains("daemon.json"));
        }
        assert_eq!(fs::read_to_string(&path)?, "{broken");
    }
    Ok(())
}
