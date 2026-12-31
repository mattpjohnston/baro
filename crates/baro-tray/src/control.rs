//! Bounded NDJSON control-pipe protocol between `baro-tray` and its spawned `baro-gui` child.

use std::io::{BufRead, Read};

use baro_core::hosts::{Endpoint, PeerOrigin};
use baro_core::types::HostId;
use serde::{Deserialize, Serialize};

use crate::model::{TrayEvent, TrayMenuCommand};

/// Hard maximum byte length of a single control-pipe NDJSON line (including trailing newline).
pub const MAX_CONTROL_LINE_BYTES: usize = 4_096;

/// Validated peer origin wire representation sent over the private parent-child control pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlPeerOrigin {
    Local,
    Registry { key: String },
    CliAlias { label: String },
    CliAdHoc { endpoints: Vec<String> },
}

impl From<&PeerOrigin> for ControlPeerOrigin {
    fn from(origin: &PeerOrigin) -> Self {
        match origin {
            PeerOrigin::Local => Self::Local,
            PeerOrigin::Registry { key } => Self::Registry {
                key: key.as_str().to_owned(),
            },
            PeerOrigin::CliAlias { label } => Self::CliAlias {
                label: label.as_str().to_owned(),
            },
            PeerOrigin::CliAdHoc { endpoints } => Self::CliAdHoc {
                endpoints: endpoints.iter().map(ToString::to_string).collect(),
            },
        }
    }
}

impl ControlPeerOrigin {
    /// Re-validates wire strings into a strongly typed [`PeerOrigin`].
    #[must_use]
    pub fn into_peer_origin(self) -> Option<PeerOrigin> {
        match self {
            Self::Local => Some(PeerOrigin::Local),
            Self::Registry { key } => Some(PeerOrigin::Registry {
                key: HostId::new(key).ok()?,
            }),
            Self::CliAlias { label } => Some(PeerOrigin::CliAlias {
                label: HostId::new(label).ok()?,
            }),
            Self::CliAdHoc { endpoints } => {
                if endpoints.is_empty() {
                    return None;
                }
                let mut parsed = Vec::with_capacity(endpoints.len());
                for raw in endpoints {
                    parsed.push(Endpoint::parse(&raw).ok()?);
                }
                Some(PeerOrigin::CliAdHoc { endpoints: parsed })
            }
        }
    }
}

/// Command sent from `baro-tray` to `baro-gui --tray-control-stdin` over stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum TrayControlCommand {
    OpenMainWindow,
    ToggleHudOverlay,
    SelectHost { origin: ControlPeerOrigin },
    Quit,
}

impl TrayControlCommand {
    /// Converts a validated wire command into the equivalent [`TrayEvent`] for `baro-gui`.
    #[must_use]
    pub fn into_tray_event(self) -> Option<TrayEvent> {
        match self {
            Self::OpenMainWindow => Some(TrayEvent::MenuAction(TrayMenuCommand::OpenMainWindow)),
            Self::ToggleHudOverlay => {
                Some(TrayEvent::MenuAction(TrayMenuCommand::ToggleHudOverlay))
            }
            Self::SelectHost { origin } => origin.into_peer_origin().map(TrayEvent::SelectHost),
            Self::Quit => Some(TrayEvent::MenuAction(TrayMenuCommand::Quit)),
        }
    }
}

/// Status event sent from `baro-gui --tray-control-stdin` back to `baro-tray` over stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum TrayControlStatus {
    HudActive { active: bool },
}

/// Encodes one [`TrayControlCommand`] as a single bounded NDJSON line ending with `\n`.
///
/// # Errors
/// Returns an error string if serialization fails or exceeds [`MAX_CONTROL_LINE_BYTES`].
pub fn encode_control_command(cmd: &TrayControlCommand) -> Result<String, String> {
    encode_line(cmd)
}

/// Decodes one bounded NDJSON line into a [`TrayControlCommand`].
///
/// # Errors
/// Returns an error string if the line exceeds [`MAX_CONTROL_LINE_BYTES`] or is invalid JSON.
pub fn decode_control_command(line: &str) -> Result<TrayControlCommand, String> {
    decode_line(line)
}

/// Encodes one [`TrayControlStatus`] as a single bounded NDJSON line ending with `\n`.
///
/// # Errors
/// Returns an error string if serialization fails or exceeds [`MAX_CONTROL_LINE_BYTES`].
pub fn encode_control_status(status: &TrayControlStatus) -> Result<String, String> {
    encode_line(status)
}

/// Decodes one bounded NDJSON line into a [`TrayControlStatus`].
///
/// # Errors
/// Returns an error string if the line exceeds [`MAX_CONTROL_LINE_BYTES`] or is invalid JSON.
pub fn decode_control_status(line: &str) -> Result<TrayControlStatus, String> {
    decode_line(line)
}

/// Reads a single newline-delimited frame from `reader`, rejecting oversized lines without
/// unbounded allocation.
///
/// Returns `Ok(None)` on clean EOF, `Ok(Some(Some(line)))` for a valid-length UTF-8 line, and
/// `Ok(Some(None))` when a line exceeded [`MAX_CONTROL_LINE_BYTES`] (drained/skipped) or was not
/// valid UTF-8.
///
/// # Errors
/// Returns an `std::io::Error` if the underlying reader fails.
pub fn read_bounded_line<R: BufRead>(reader: &mut R) -> std::io::Result<Option<Option<String>>> {
    let mut buf = Vec::new();
    let limit = (MAX_CONTROL_LINE_BYTES as u64).saturating_add(1);
    let read = reader.take(limit).read_until(b'\n', &mut buf)?;
    if read == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_CONTROL_LINE_BYTES || (!buf.ends_with(b"\n") && read as u64 == limit) {
        if !buf.ends_with(b"\n") {
            loop {
                let avail = reader.fill_buf()?;
                if avail.is_empty() {
                    break;
                }
                if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let len = avail.len();
                reader.consume(len);
            }
        }
        return Ok(Some(None));
    }
    let Ok(line) = String::from_utf8(buf) else {
        return Ok(Some(None));
    };
    Ok(Some(Some(line)))
}

fn encode_line<T: Serialize>(value: &T) -> Result<String, String> {
    let mut line = serde_json::to_string(value).map_err(|err| err.to_string())?;
    line.push('\n');
    if line.len() > MAX_CONTROL_LINE_BYTES {
        return Err(format!(
            "control frame exceeds {MAX_CONTROL_LINE_BYTES} bytes"
        ));
    }
    Ok(line)
}

fn decode_line<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T, String> {
    if line.len() > MAX_CONTROL_LINE_BYTES {
        return Err(format!(
            "control frame exceeds {MAX_CONTROL_LINE_BYTES} bytes"
        ));
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(String::from("empty control frame"));
    }
    serde_json::from_str(trimmed).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use baro_core::hosts::{Endpoint, PeerOrigin};
    use baro_core::types::HostId;

    use super::{
        ControlPeerOrigin, MAX_CONTROL_LINE_BYTES, TrayControlCommand, TrayControlStatus,
        decode_control_command, decode_control_status, encode_control_command,
        encode_control_status, read_bounded_line,
    };
    use crate::model::{TrayEvent, TrayMenuCommand};

    #[test]
    fn control_commands_and_statuses_round_trip_all_variants() {
        let cases = vec![
            (
                TrayControlCommand::OpenMainWindow,
                TrayEvent::MenuAction(TrayMenuCommand::OpenMainWindow),
            ),
            (
                TrayControlCommand::ToggleHudOverlay,
                TrayEvent::MenuAction(TrayMenuCommand::ToggleHudOverlay),
            ),
            (
                TrayControlCommand::Quit,
                TrayEvent::MenuAction(TrayMenuCommand::Quit),
            ),
            (
                TrayControlCommand::SelectHost {
                    origin: ControlPeerOrigin::from(&PeerOrigin::Local),
                },
                TrayEvent::SelectHost(PeerOrigin::Local),
            ),
            (
                TrayControlCommand::SelectHost {
                    origin: ControlPeerOrigin::from(&PeerOrigin::Registry {
                        key: HostId::new("gpu-box").expect("id"),
                    }),
                },
                TrayEvent::SelectHost(PeerOrigin::Registry {
                    key: HostId::new("gpu-box").expect("id"),
                }),
            ),
            (
                TrayControlCommand::SelectHost {
                    origin: ControlPeerOrigin::from(&PeerOrigin::CliAlias {
                        label: HostId::new("lab").expect("id"),
                    }),
                },
                TrayEvent::SelectHost(PeerOrigin::CliAlias {
                    label: HostId::new("lab").expect("id"),
                }),
            ),
            (
                TrayControlCommand::SelectHost {
                    origin: ControlPeerOrigin::from(&PeerOrigin::CliAdHoc {
                        endpoints: vec![Endpoint::parse("tcp://10.0.0.5:47621").expect("ep")],
                    }),
                },
                TrayEvent::SelectHost(PeerOrigin::CliAdHoc {
                    endpoints: vec![Endpoint::parse("tcp://10.0.0.5:47621").expect("ep")],
                }),
            ),
        ];

        for (cmd, expected_event) in cases {
            let line = encode_control_command(&cmd).expect("encode cmd");
            let decoded = decode_control_command(&line).expect("decode cmd");
            assert_eq!(decoded, cmd);
            assert_eq!(decoded.into_tray_event(), Some(expected_event));
        }

        for active in [false, true] {
            let status = TrayControlStatus::HudActive { active };
            let line = encode_control_status(&status).expect("encode status");
            assert_eq!(decode_control_status(&line).expect("decode status"), status);
        }
    }

    #[test]
    fn control_decoder_rejects_oversized_malformed_and_invalid_origins() {
        let oversized = format!(
            "{{\"cmd\":\"quit\",\"pad\":\"{}\"}}\n",
            "x".repeat(MAX_CONTROL_LINE_BYTES)
        );
        assert!(decode_control_command(&oversized).is_err());
        assert!(decode_control_command("{not json").is_err());
        assert!(decode_control_command("   \n").is_err());
        assert!(decode_control_status("{\"event\":\"unknown\"}").is_err());

        let bad_adhoc = TrayControlCommand::SelectHost {
            origin: ControlPeerOrigin::CliAdHoc {
                endpoints: vec![String::from("ftp://bad")],
            },
        };
        assert_eq!(bad_adhoc.into_tray_event(), None);

        let mut bad_utf8 = Cursor::new(b"\xff\xfe\n{\"cmd\":\"quit\"}\n".to_vec());
        assert_eq!(
            read_bounded_line(&mut bad_utf8).expect("utf8 line 1"),
            Some(None)
        );
        let after_bad_utf8 = read_bounded_line(&mut bad_utf8)
            .expect("utf8 line 2")
            .flatten()
            .expect("payload after bad utf8");
        assert_eq!(
            decode_control_command(&after_bad_utf8).expect("decode after bad utf8"),
            TrayControlCommand::Quit
        );

        let stream = format!("{oversized}{{\"cmd\":\"quit\"}}\n");
        let mut reader = Cursor::new(stream.into_bytes());
        assert_eq!(read_bounded_line(&mut reader).expect("line 1"), Some(None));
        let second = read_bounded_line(&mut reader)
            .expect("line 2")
            .flatten()
            .expect("second payload");
        assert_eq!(
            decode_control_command(&second).expect("decode second"),
            TrayControlCommand::Quit
        );
        assert_eq!(read_bounded_line(&mut reader).expect("eof"), None);
    }
}
