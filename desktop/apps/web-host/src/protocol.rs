//! Bounded line-delimited JSON IPC protocol matching `WebToolHostProtocol.cs`.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{HostError, bound_message};
use crate::redact::redact_secrets;
use crate::shortcut::WebShortcutMessage;

pub const MAXIMUM_FRAME_LENGTH: usize = 16 * 1024;
pub const MAXIMUM_STATE_MESSAGE_LENGTH: usize = 1024;
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SurfaceState {
    Loading,
    Ready,
    Suspended,
    Unavailable,
    Failed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HostBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub visible: bool,
    pub clip_x: i32,
    pub clip_y: i32,
    pub clip_width: i32,
    pub clip_height: i32,
}

impl HostBounds {
    pub fn clamped(self) -> Self {
        let width = self.width.clamp(1, 32767);
        let height = self.height.clamp(1, 32767);
        let clip_x = self.clip_x.clamp(0, width);
        let clip_y = self.clip_y.clamp(0, height);
        let clip_width = self.clip_width.max(0).min(width - clip_x);
        let clip_height = self.clip_height.max(0).min(height - clip_y);
        Self {
            x: self.x,
            y: self.y,
            width,
            height,
            visible: self.visible,
            clip_x,
            clip_y,
            clip_width,
            clip_height,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum HostCommand {
    Bounds(HostBounds),
    Reload,
    Navigate {
        #[serde(default)]
        source: String,
    },
    Focus {
        #[serde(default)]
        direction: String,
    },
    BridgeResponse {
        #[serde(default)]
        payload: Value,
    },
    SetActive {
        active: bool,
    },
    SetPinned {
        pinned: bool,
    },
    SetOperationActive {
        #[serde(rename = "operationId")]
        operation_id: String,
        active: bool,
    },
    Activity,
    Suspend,
    Resume,
    OpenExternal,
    Shutdown,
}

impl HostCommand {
    pub fn parse_line(line: &str) -> Option<Self> {
        if line.len() > MAXIMUM_FRAME_LENGTH {
            return None;
        }
        serde_json::from_str(line).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum HostEventPayload {
    State {
        state: SurfaceState,
        #[serde(default)]
        message: String,
        #[serde(default)]
        phase: String,
    },
    Shortcut {
        gesture: String,
    },
    FocusMove {
        direction: String,
    },
    BridgeRequest {
        payload: Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostEvent {
    #[serde(flatten)]
    pub payload: HostEventPayload,
    pub pid: u32,
    #[serde(rename = "protocolVersion")]
    pub protocol_version: u32,
}

impl HostEvent {
    pub fn state(pid: u32, state: SurfaceState, message: &str, phase: &str) -> Self {
        let safe_message = bound_message(&redact_secrets(message), MAXIMUM_STATE_MESSAGE_LENGTH);
        Self {
            payload: HostEventPayload::State {
                state,
                message: safe_message,
                phase: phase.to_owned(),
            },
            pid,
            protocol_version: PROTOCOL_VERSION,
        }
    }

    pub fn shortcut(pid: u32, gesture: impl Into<String>) -> Self {
        Self {
            payload: HostEventPayload::Shortcut {
                gesture: gesture.into(),
            },
            pid,
            protocol_version: PROTOCOL_VERSION,
        }
    }

    pub fn focus_move(pid: u32, direction: &str) -> Result<Self, HostError> {
        if !matches!(direction, "next" | "previous") {
            return Err(HostError::protocol("Invalid focusMove direction."));
        }
        Ok(Self {
            payload: HostEventPayload::FocusMove {
                direction: direction.to_owned(),
            },
            pid,
            protocol_version: PROTOCOL_VERSION,
        })
    }

    pub fn bridge_request(pid: u32, payload: Value) -> Result<Self, HostError> {
        let encoded = serde_json::to_string(&payload)
            .map_err(|_| HostError::protocol("Invalid bridgeRequest payload."))?;
        if encoded.is_empty() || encoded.len() > MAXIMUM_FRAME_LENGTH {
            return Err(HostError::protocol(
                "bridgeRequest payload exceeded the 16 KiB limit.",
            ));
        }
        Ok(Self {
            payload: HostEventPayload::BridgeRequest { payload },
            pid,
            protocol_version: PROTOCOL_VERSION,
        })
    }

    /// Strict parser matching `WebSurfaceControl.TryReadHostEvent`.
    pub fn parse_and_validate(line: &str, expected_pid: u32) -> Result<Self, HostError> {
        if line.len() > MAXIMUM_FRAME_LENGTH {
            return Err(HostError::protocol(
                "WebToolHost protocol frame exceeded its 16 KiB limit.",
            ));
        }
        let event: Self = serde_json::from_str(line)
            .map_err(|_| HostError::protocol("Invalid WebToolHost protocol JSON frame."))?;
        if event.protocol_version != PROTOCOL_VERSION || event.pid != expected_pid {
            return Err(HostError::protocol(
                "WebToolHost event failed pid or protocolVersion validation.",
            ));
        }
        match &event.payload {
            HostEventPayload::State { message, .. } => {
                if message.chars().count() > MAXIMUM_STATE_MESSAGE_LENGTH {
                    return Err(HostError::protocol(
                        "WebToolHost state message exceeded 1024 characters.",
                    ));
                }
            }
            HostEventPayload::Shortcut { gesture } => {
                WebShortcutMessage::parse(gesture)
                    .ok_or_else(|| HostError::protocol("Invalid shortcut gesture envelope."))?;
            }
            HostEventPayload::FocusMove { direction } => {
                if !matches!(direction.as_str(), "next" | "previous") {
                    return Err(HostError::protocol("Invalid focusMove direction."));
                }
            }
            HostEventPayload::BridgeRequest { payload } => {
                let raw = serde_json::to_string(payload)
                    .map_err(|_| HostError::protocol("Invalid bridgeRequest JSON."))?;
                if raw.is_empty() || raw.len() > MAXIMUM_FRAME_LENGTH {
                    return Err(HostError::protocol(
                        "bridgeRequest payload exceeded the 16 KiB limit.",
                    ));
                }
            }
        }
        Ok(event)
    }

    pub fn write_line<W: Write>(&self, writer: &mut W) -> Result<(), HostError> {
        let mut json = serde_json::to_string(self)
            .map_err(|_| HostError::protocol("Could not serialize host event."))?;
        if json.len() > MAXIMUM_FRAME_LENGTH {
            return Err(HostError::protocol(
                "Outgoing host event exceeded the 16 KiB limit.",
            ));
        }
        json.push('\n');
        writer.write_all(json.as_bytes())?;
        writer.flush()?;
        Ok(())
    }
}

/// Reads a single `\n`-delimited UTF-8 frame without ever allocating past `MAXIMUM_FRAME_LENGTH`.
///
/// Returns `Ok(None)` cleanly on EOF with zero pending bytes.
pub fn read_bounded_frame<R: Read>(reader: &mut R) -> Result<Option<String>, HostError> {
    let mut frame = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let read = reader.read(&mut byte)?;
        if read == 0 {
            if frame.is_empty() {
                return Ok(None);
            }
            break;
        }
        if byte[0] == b'\n' {
            if frame.last() == Some(&b'\r') {
                frame.pop();
            }
            break;
        }
        if frame.len() >= MAXIMUM_FRAME_LENGTH {
            return Err(HostError::protocol(
                "WebToolHost protocol frame exceeded its 16 KiB limit.",
            ));
        }
        frame.push(byte[0]);
    }
    let text = String::from_utf8(frame)
        .map_err(|_| HostError::protocol("WebToolHost protocol frame was not valid UTF-8."))?;
    Ok(Some(text))
}
