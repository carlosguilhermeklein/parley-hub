//! What Parley Hub and its Teams calls helper (`parley-hub-calls`) say to
//! each other, one JSON object per line over the helper's stdin and stdout.
//!
//! The helper runs rusty-teams' call engine, whose libwebrtc carries
//! BoringSSL; the app's archive is encrypted with OpenSSL, and the two cannot
//! be linked into one program. The helper owns no sign-in of its own: it
//! borrows the app's signed-in Teams web view through [`Ask`]s, which the app
//! answers from its own transport.
//!
//! Video frames do not go over the lines: the app opens a named pipe for
//! them and hands its name to the helper (`--video-pipe`), and each frame
//! crosses it in the binary layout [`encode_frame`] writes.
//!
//! This file is shared by both programs (the helper includes it by path), so
//! it uses nothing but serde.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// From the app to the helper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ToHelper {
    /// Calls the people of the chat `chat`: one in a one-to-one chat, every
    /// other member in a group chat. With `video` the camera starts on.
    Place {
        chat: String,
        callees: Vec<WireCallee>,
        video: bool,
    },
    /// Joins the meeting of the meeting chat `chat` if it is running, with
    /// the camera on when `video`.
    Join {
        chat: String,
        video: bool,
    },
    /// Answers the call that rings, with the camera on when `video`.
    Answer {
        video: bool,
    },
    /// Declines the call that rings.
    Decline,
    /// Leaves the call.
    Hangup,
    Mute {
        muted: bool,
    },
    /// Turns our camera on or off.
    Camera {
        on: bool,
    },
    /// The answer to the helper's [`Ask`] `id`.
    Reply {
        id: u64,
        result: WireResult,
    },
    /// A protocol event from the web view tab `tab`.
    TabEvent {
        tab: u64,
        method: String,
        params: Value,
    },
    /// The web view tab `tab` is gone.
    TabClosed {
        tab: u64,
    },
}

/// From the helper to the app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum FromHelper {
    /// The call engine is up: calls can be placed and rung.
    Ready,
    /// The call engine could not start; the helper exits.
    EngineFailed {
        reason: String,
    },
    /// The call placed is calling (`ringing` false) or ringing the person.
    Progress {
        ringing: bool,
    },
    Connecting,
    Connected,
    Muted {
        muted: bool,
    },
    /// The call is over.
    Ended {
        reason: WireEnd,
    },
    /// The engine let the call go without saying why.
    Gone,
    /// The meeting asked to join is not running: no one has started it.
    NotRunning,
    /// Someone calls us.
    Incoming {
        caller_mri: String,
        caller_name: String,
        thread_id: Option<String>,
        is_group: bool,
        /// Whether it is a video call.
        #[serde(default)]
        video: bool,
    },
    /// The call that rang stopped ringing here.
    RingEnded {
        kind: WireEnd,
    },
    /// The call that rang was gone by the time it was answered.
    AnswerFailed,
    /// Who is on the call, as the call service lists them, ourselves left out.
    Roster {
        people: Vec<WirePerson>,
    },
    /// Our camera is on or off.
    Camera {
        on: bool,
    },
    /// A picture stopped: our camera's (`who` empty), a person's, or the
    /// shared screen's ([`SCREEN`]).
    VideoStopped {
        who: Option<String>,
    },
    /// Someone shares their screen (`who`, when the call service names
    /// them), or no one does any more (`sharing` false).
    Sharing {
        sharing: bool,
        who: Option<String>,
    },
    /// A question for the app's web view, answered with [`ToHelper::Reply`].
    Ask {
        id: u64,
        ask: Ask,
    },
    /// The helper no longer uses the web view tab `tab`.
    CloseTab {
        tab: u64,
    },
    /// While held the web view must not navigate on its own.
    Hold {
        held: bool,
    },
}

/// What the helper asks of the app's signed-in web view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Ask {
    Check,
    /// Opens a tab on the Teams app, known as `tab` from then on; answers
    /// `true`, or `false` when there is no Teams tab.
    Open {
        tab: u64,
        with_events: bool,
    },
    /// Reloads the Teams app so it fetches tokens again.
    Wake,
    /// Answers `{"login_pending": bool, "app_tab_open": bool}`.
    Diagnose,
    /// A protocol method on the tab `tab`.
    TabCall {
        tab: u64,
        method: String,
        params: Value,
    },
}

/// Someone to call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCallee {
    pub mri: String,
    pub name: String,
}

/// One person on a call's roster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePerson {
    pub mri: String,
    pub name: String,
    /// Waiting in the lobby rather than in the call.
    pub waiting: bool,
    pub muted: bool,
    /// Their camera is on.
    pub video: bool,
}

/// The outcome of an [`Ask`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum WireResult {
    Ok { value: Value },
    Err { error: WireError },
}

/// A failed [`Ask`], as close to the session's own error as matters to it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum WireError {
    NoAppTab,
    LoginRequired { detail: String },
    NoFreshToken { scope: String, detail: String },
    WriteInterrupted { detail: String },
    Other { detail: String },
}

/// Why a call ended, or a ring stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireEnd {
    /// We hung up.
    Hangup,
    /// We cancelled it before it was up.
    Cancelled,
    Declined,
    NoAnswer,
    Unavailable,
    AnsweredElsewhere,
    MediaError,
    /// The other side ended it some other way.
    Remote,
    /// The connection dropped.
    Dropped,
    Failed,
}

/// One message as a line, without its newline.
pub fn encode<T: Serialize>(message: &T) -> String {
    serde_json::to_string(message).unwrap_or_default()
}

/// One line as a message, `None` when it is not one.
pub fn decode<T: for<'de> Deserialize<'de>>(line: &str) -> Option<T> {
    serde_json::from_str(line.trim()).ok()
}

/// The `who` of the shared screen's frames: no person's id looks like it.
pub const SCREEN: &str = "screen";

/// One video frame on the video pipe: our camera's (`who` `None`), a
/// person's, or the shared screen's ([`SCREEN`]), as tightly packed BGRA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub who: Option<String>,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// The most a frame may carry: a 2560 by 1600 picture, far above the
/// 640-pixel-wide pictures of people a call sends.
pub const MAX_FRAME_BYTES: usize = 2560 * 1600 * 4;

/// A frame's header: the length of `who` (0 for our camera), width, height
/// and the length of the pixels, each a little-endian `u32`.
pub const FRAME_HEADER: usize = 16;

/// A frame as the bytes the video pipe carries.
pub fn encode_frame(frame: &Frame) -> Vec<u8> {
    let who = frame.who.as_deref().unwrap_or_default().as_bytes();
    let mut bytes = Vec::with_capacity(FRAME_HEADER + who.len() + frame.bgra.len());
    for value in [
        who.len() as u32,
        frame.width,
        frame.height,
        frame.bgra.len() as u32,
    ] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes.extend_from_slice(who);
    bytes.extend_from_slice(&frame.bgra);
    bytes
}

/// What a frame's header says follows it: the length of `who` and of the
/// pixels, with width and height; `None` when it cannot be a frame.
pub fn frame_header(header: &[u8; FRAME_HEADER]) -> Option<(usize, u32, u32, usize)> {
    let word = |at: usize| {
        u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    let (who, width, height, pixels) = (word(0) as usize, word(4), word(8), word(12) as usize);
    let fits = who <= 1024
        && pixels <= MAX_FRAME_BYTES
        && (width as usize)
            .checked_mul(height as usize)
            .and_then(|area| area.checked_mul(4))
            == Some(pixels);
    fits.then_some((who, width, height, pixels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_message_crosses_the_pipe_unchanged() {
        let to = [
            ToHelper::Place {
                chat: "19:a_b@unq.gbl.spaces".into(),
                callees: vec![WireCallee {
                    mri: "8:orgid:b".into(),
                    name: "Bea".into(),
                }],
                video: true,
            },
            ToHelper::Join {
                chat: "19:meeting_x@thread.v2".into(),
                video: false,
            },
            ToHelper::Answer { video: false },
            ToHelper::Mute { muted: true },
            ToHelper::Camera { on: true },
            ToHelper::Reply {
                id: 7,
                result: WireResult::Err {
                    error: WireError::NoFreshToken {
                        scope: "ic3".into(),
                        detail: String::new(),
                    },
                },
            },
            ToHelper::TabEvent {
                tab: 2,
                method: "Runtime.bindingCalled".into(),
                params: serde_json::json!({"name": "x", "payload": "{}"}),
            },
        ];
        for message in to {
            let line = encode(&message);
            assert!(!line.contains('\n'));
            assert_eq!(decode::<ToHelper>(&line), Some(message));
        }
        let from = [
            FromHelper::Ended {
                reason: WireEnd::AnsweredElsewhere,
            },
            FromHelper::Roster {
                people: vec![WirePerson {
                    mri: "8:orgid:c".into(),
                    name: "Caio".into(),
                    waiting: false,
                    muted: true,
                    video: true,
                }],
            },
            FromHelper::VideoStopped { who: None },
            FromHelper::NotRunning,
            FromHelper::Sharing {
                sharing: true,
                who: Some("8:orgid:c".into()),
            },
            FromHelper::Ask {
                id: 3,
                ask: Ask::TabCall {
                    tab: 1,
                    method: "Runtime.evaluate".into(),
                    params: serde_json::json!({"expression": "1"}),
                },
            },
        ];
        for message in from {
            assert_eq!(decode::<FromHelper>(&encode(&message)), Some(message));
        }
        assert_eq!(decode::<FromHelper>("not json"), None);
    }

    #[test]
    fn a_frame_crosses_the_video_pipe_unchanged() {
        let frame = Frame {
            who: Some("8:orgid:c".into()),
            width: 2,
            height: 1,
            bgra: vec![1, 2, 3, 255, 4, 5, 6, 255],
        };
        let bytes = encode_frame(&frame);
        let header: [u8; FRAME_HEADER] = bytes[..FRAME_HEADER].try_into().unwrap();
        let (who, width, height, pixels) = frame_header(&header).unwrap();
        assert_eq!((who, width, height, pixels), (9, 2, 1, 8));
        let body = &bytes[FRAME_HEADER..];
        assert_eq!(&body[..who], b"8:orgid:c");
        assert_eq!(&body[who..], frame.bgra.as_slice());
        // Our camera's frame names no one.
        let own = encode_frame(&Frame { who: None, ..frame });
        assert_eq!(&own[..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn a_header_that_cannot_be_a_frame_is_refused() {
        let mut header = [0u8; FRAME_HEADER];
        header[4..8].copy_from_slice(&2u32.to_le_bytes());
        header[8..12].copy_from_slice(&2u32.to_le_bytes());
        // 2 by 2 is 16 bytes, not 15.
        header[12..16].copy_from_slice(&15u32.to_le_bytes());
        assert_eq!(frame_header(&header), None);
        header[12..16].copy_from_slice(&16u32.to_le_bytes());
        assert_eq!(frame_header(&header), Some((0, 2, 2, 16)));
        header[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(frame_header(&header), None);
    }
}
