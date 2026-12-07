//! The helper's private wire protocol, version 3: length-prefixed JSON frames over the Unix socket,
//! shared by the daemon and the client as pure encode and decode functions.
//!
//! **Framing.** Every frame is a 4-byte big-endian length followed by that many bytes of one JSON
//! object. A length of 0 or over [`MAX_FRAME`] is refused as soon as the header is read, before
//! anything is buffered for it ([`FrameDecoder`]).
//!
//! **Session.** The server speaks first: one [`Message::Hello`] with [`PROTO`], the package
//! version, the compile-time [`BUILD_ID`] and the instance. The client then sends [`Request`]s; one
//! connection carries any number of holds, each named by a client-chosen [`HoldId`] that is unique
//! on that connection while it lives. Closing the connection releases every hold on it, which
//! cannot fail. Replies and events ([`Message`]):
//! - `Acquire{hold, spec}` → `Ok{hold}`, then `State{hold, paused}` once sleep is really disabled
//!   (or the hold is paused), and later `State`s and one final `Ended{hold, reason}`; or
//!   `Error{hold, code, message}` when it is refused.
//! - `Update{hold, spec}` → `Ok{hold}` (the deadline restarts from receipt; the limits apply at
//!   once), or `Error{hold, …}`.
//! - `Release{hold}` → `Ended{hold, released}`.
//! - `Status` → one `Status`. `SubscribeStatus` → a `Status` now and another on every change.
//! - A connection-level failure is `Error` without `hold`, after which the server closes:
//!   a malformed frame, a peer that is not an administrator, the connection limit, shutdown, or
//!   no request within 2 s of the greeting.
//!
//! **Compatibility.** Within one `PROTO` the server may add fields and message types; clients
//! ignore unknown fields, unknown message types and unknown `Ended` reasons (read as errors). The
//! daemon's decoder is strict: unknown request types or fields, values out of range, or a
//! duplicate key make the whole frame, and every frame read with it, a `bad-request`.

use std::fmt;

use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};

use caffeinate2_sys::system::ThermalLevel;

/// The protocol number in the greeting. Removing or renaming anything bumps it.
pub const PROTO: u32 = 3;
/// The largest frame body, in bytes. A STATUS with 64 holds and 64-byte names is about 20 KB.
pub const MAX_FRAME: usize = 256 * 1024;
/// The most bytes a hold's `name` may have.
pub const MAX_NAME: usize = 64;
/// The largest `deadline`, in seconds: 365 days.
pub const MAX_DEADLINE: u32 = 31_536_000;
/// The largest `on_behalf_of` pid.
pub const MAX_PID: i32 = 99_998;
/// The most bytes a hold's `program` may have.
pub const MAX_PROGRAM: usize = 256;
/// The battery floor of a hold spec without `floor`.
pub const DEFAULT_FLOOR: u8 = 15;
/// The build identity in the greeting: `<version>+<source hash>`, fixed at compile time by this
/// crate's build script, so the helper and the clients built from one source tree carry the same
/// id and a stale helper is told apart without hashing its binary.
pub const BUILD_ID: &str = env!("CAFFEINATE2_BUILD_ID");

/// A hold's name on its connection, chosen by the client.
pub type HoldId = u64;

/// The greeting, the server's first frame on every connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Greeting {
    /// [`PROTO`].
    pub proto: u32,
    /// The package version, for humans only; never compared.
    pub version: String,
    /// The daemon's [`BUILD_ID`].
    pub build: String,
    /// `prod` or `dev`.
    pub instance: String,
}

impl Greeting {
    /// This build's greeting for `instance`.
    #[must_use]
    pub fn ours(instance: &str) -> Greeting {
        Greeting {
            proto: PROTO,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            build: BUILD_ID.to_owned(),
            instance: instance.to_owned(),
        }
    }
}

/// What a hold asks for. Defaults: no deadline, floor 15, heat rule on, no resume.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HoldSpec {
    /// Seconds from receipt, `1..=MAX_DEADLINE`, on `CLOCK_MONOTONIC_RAW` (counts sleep).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline: Option<u32>,
    /// Battery percent `0..=100` at or below which the hold steps aside on battery; 0 = none.
    pub floor: u8,
    /// Step aside at `sleeping` thermal pressure.
    pub thermal: bool,
    /// A limit pauses the hold instead of ending it.
    pub resume: bool,
    /// The program held for, `1..=MAX_PID`; display only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<i32>,
    /// `1..=MAX_NAME` bytes without control characters; without it the daemon names the hold
    /// after the client process.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The program an App Watcher hold is for, as its key (`app:<bundle id>` or `cmd:<name>`),
    /// `1..=MAX_PROGRAM` bytes without control characters. Absent on a session hold (the menu
    /// bar's own, `caff -e`). The daemon only reports it back, so `caff status` can tell what a
    /// hold covers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

impl Default for HoldSpec {
    fn default() -> HoldSpec {
        HoldSpec {
            deadline: None,
            floor: DEFAULT_FLOOR,
            thermal: true,
            resume: true,
            on_behalf_of: None,
            name: None,
            program: None,
        }
    }
}

impl HoldSpec {
    /// Whether every value is in range.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.deadline
            .is_none_or(|d| (1..=MAX_DEADLINE).contains(&d))
            && self.floor <= 100
            && self.on_behalf_of.is_none_or(|p| (1..=MAX_PID).contains(&p))
            && self.name.as_deref().is_none_or(valid_name)
            && self.program.as_deref().is_none_or(valid_program)
    }
}

/// 1..=256 bytes with no control character.
fn valid_program(program: &str) -> bool {
    (1..=MAX_PROGRAM).contains(&program.len()) && !program.chars().any(char::is_control)
}

/// 1..=64 bytes with no control character.
fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME).contains(&name.len()) && !name.chars().any(char::is_control)
}

/// Cuts `name` to at most 64 bytes at a char boundary.
#[must_use]
pub fn truncate_name(name: &str) -> &str {
    let mut end = name.len().min(MAX_NAME);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// A client's request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Take a new hold named `hold` on this connection.
    Acquire { hold: HoldId, spec: HoldSpec },
    /// Replace a live hold's spec.
    Update { hold: HoldId, spec: HoldSpec },
    /// End a hold.
    Release { hold: HoldId },
    /// One status reply.
    Status,
    /// A status reply now and on every change, until the connection closes.
    SubscribeStatus,
}

/// A request with nothing but its type.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bare {
    #[serde(rename = "type")]
    _type: String,
}

/// A frame the daemon refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadRequest(pub String);

impl fmt::Display for BadRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Request {
    /// The daemon's strict decoder: one frame body.
    ///
    /// # Errors
    /// Not a known request, an unknown field, or a value out of range.
    pub fn decode(body: &[u8]) -> Result<Request, BadRequest> {
        let bad = |e: serde_json::Error| BadRequest(e.to_string());
        let r: Request = serde_json::from_slice(body).map_err(bad)?;
        // Serde does not apply `deny_unknown_fields` to an internally tagged unit variant.
        if matches!(r, Request::Status | Request::SubscribeStatus) {
            serde_json::from_slice::<Bare>(body).map_err(bad)?;
        }
        match &r {
            Request::Acquire { spec, .. } | Request::Update { spec, .. } if !spec.valid() => {
                Err(BadRequest("a value is out of range".to_owned()))
            }
            _ => Ok(r),
        }
    }
}

/// How many percentage points above its floor the battery must be back at, still unplugged, for a
/// battery pause to resume. The gap keeps a reading that wobbles around the floor from pausing and
/// resuming over and over.
pub const BATTERY_RESUME_MARGIN: u8 = 5;

/// The limit that paused, refused or ended a hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    /// The battery floor.
    Battery,
    /// The heat rule (`sleeping` pressure).
    Thermal,
}

impl Limit {
    /// `battery` or `thermal`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Limit::Battery => "battery",
            Limit::Thermal => "thermal",
        }
    }
}

/// Why a hold ended. On the wire a string: the variant's name, or `error:<token>`; a reason this
/// client does not know reads as `Error` with the whole string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum End {
    /// The deadline elapsed.
    Deadline,
    /// The battery floor, without resume.
    Battery,
    /// The heat rule, without resume.
    Thermal,
    /// `SleepDisabled` was cleared outside caffeinate2. No automatic re-hold may follow.
    Override,
    /// The helper is stopping; the client reconnects.
    Shutdown,
    /// The client released it.
    Released,
    /// The OS refused: `record-write-failed` or `set-failed`.
    Error(String),
}

impl End {
    /// The wire string.
    #[must_use]
    pub fn token(&self) -> String {
        match self {
            End::Deadline => "deadline".to_owned(),
            End::Battery => "battery".to_owned(),
            End::Thermal => "thermal".to_owned(),
            End::Override => "override".to_owned(),
            End::Shutdown => "shutdown".to_owned(),
            End::Released => "released".to_owned(),
            End::Error(t) => format!("error:{t}"),
        }
    }

    /// The reason a wire string names.
    #[must_use]
    pub fn from_token(s: &str) -> End {
        match s {
            "deadline" => End::Deadline,
            "battery" => End::Battery,
            "thermal" => End::Thermal,
            "override" => End::Override,
            "shutdown" => End::Shutdown,
            "released" => End::Released,
            other => End::Error(other.strip_prefix("error:").unwrap_or(other).to_owned()),
        }
    }
}

impl Serialize for End {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.token())
    }
}

impl<'de> Deserialize<'de> for End {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<End, D::Error> {
        let s = String::deserialize(d)?;
        Ok(End::from_token(&s))
    }
}

/// A refusal's code and name, in `Message::Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusal {
    /// 1: a malformed frame or request.
    BadRequest,
    /// 2: the connection or hold limit.
    Busy,
    /// 3: the battery floor, without resume.
    Battery,
    /// 4: `sleeping` pressure with the heat rule, without resume.
    Thermal,
    /// 5: the daemon is stopping.
    ShuttingDown,
    /// 6: no request within 2 s of the greeting.
    Timeout,
    /// 7: the peer is not an administrator.
    Forbidden,
    /// 8: the setting could not be read just now.
    Unavailable,
    /// 9: `Update` or `Release` of a hold this connection does not have.
    UnknownHold,
    /// 10: `Acquire` with the id of a live hold.
    DuplicateHold,
    /// 11: this macOS has no call that writes `SleepDisabled` (the private
    /// `IOPMSetSystemPowerSetting` is gone), so no hold can ever be taken.
    Unsupported,
}

impl Refusal {
    /// Every refusal, in code order.
    pub const ALL: [Refusal; 11] = [
        Refusal::BadRequest,
        Refusal::Busy,
        Refusal::Battery,
        Refusal::Thermal,
        Refusal::ShuttingDown,
        Refusal::Timeout,
        Refusal::Forbidden,
        Refusal::Unavailable,
        Refusal::UnknownHold,
        Refusal::DuplicateHold,
        Refusal::Unsupported,
    ];

    /// The numeric code.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Refusal::BadRequest => 1,
            Refusal::Busy => 2,
            Refusal::Battery => 3,
            Refusal::Thermal => 4,
            Refusal::ShuttingDown => 5,
            Refusal::Timeout => 6,
            Refusal::Forbidden => 7,
            Refusal::Unavailable => 8,
            Refusal::UnknownHold => 9,
            Refusal::DuplicateHold => 10,
            Refusal::Unsupported => 11,
        }
    }

    /// The name, which is the error's `message`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Refusal::BadRequest => "bad-request",
            Refusal::Busy => "busy",
            Refusal::Battery => "battery",
            Refusal::Thermal => "thermal",
            Refusal::ShuttingDown => "shutting-down",
            Refusal::Timeout => "timeout",
            Refusal::Forbidden => "forbidden",
            Refusal::Unavailable => "unavailable",
            Refusal::UnknownHold => "unknown-hold",
            Refusal::DuplicateHold => "duplicate-hold",
            Refusal::Unsupported => "unsupported",
        }
    }

    /// The message refusing `hold`, or the connection when `None`.
    #[must_use]
    pub fn message(self, hold: Option<HoldId>) -> Message {
        Message::Error {
            hold,
            code: self.code(),
            message: self.name().to_owned(),
        }
    }
}

/// The `battery` field of a status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Battery {
    /// `0..=100`.
    Percent(u8),
    /// No internal battery.
    Absent,
    /// The last power read failed.
    Unreadable,
}

/// A status reply.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Status {
    /// The setting as last read; `None` when that read failed.
    pub sleep_disabled: Option<bool>,
    /// The ownership record is ours.
    pub owned: bool,
    pub battery: Battery,
    /// The battery is not on AC.
    pub draining: bool,
    #[serde(with = "thermal_name")]
    pub thermal: ThermalLevel,
    /// The last error token.
    pub error: Option<String>,
    /// This macOS has no call that writes `SleepDisabled`: every `Acquire` is refused with
    /// `unsupported`. Absent (false) from a helper that can write it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsupported: bool,
    /// Every hold, in id order.
    pub holds: Vec<StatusHold>,
}

/// One hold in a status. Times are wall-clock Unix seconds, for display.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StatusHold {
    /// The daemon's id for it, unique within a run.
    pub id: u64,
    /// `None` while active.
    pub paused: Option<Limit>,
    pub since: u64,
    /// The connecting user.
    pub uid: u32,
    /// The connecting process.
    pub client_pid: i32,
    /// The program held for (`on_behalf_of`).
    pub pid: Option<i32>,
    pub deadline: Option<u64>,
    pub floor: u8,
    pub thermal: bool,
    pub resume: bool,
    pub name: String,
    /// The spec's `program`: set on an App Watcher hold, absent on a session hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

mod thermal_name {
    use super::{Deserialize, Deserializer, Serializer, ThermalLevel, de};

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's `with` calls it with a reference"
    )]
    pub(super) fn serialize<S: Serializer>(t: &ThermalLevel, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(t.name())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ThermalLevel, D::Error> {
        let s = String::deserialize(d)?;
        ThermalLevel::from_name(&s).ok_or_else(|| de::Error::custom("unknown thermal level"))
    }
}

/// What the server sends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    /// The greeting, first on every connection.
    Hello(Greeting),
    /// `Acquire` or `Update` of `hold` accepted.
    Ok { hold: HoldId },
    /// A refusal of `hold`'s request, or of the connection when `hold` is absent (then the server
    /// closes).
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hold: Option<HoldId>,
        code: u32,
        message: String,
    },
    /// `hold` is active (sleep is disabled for it), or paused by a limit.
    State {
        hold: HoldId,
        #[serde(default)]
        paused: Option<Limit>,
    },
    /// `hold` is over; nothing more comes for it.
    Ended { hold: HoldId, reason: End },
    /// A status reply.
    Status(Status),
    /// A message type this client does not know; ignored.
    #[serde(other)]
    Unknown,
}

impl Message {
    /// The client's decoder: one frame body.
    ///
    /// # Errors
    /// Not JSON, or a known message with missing or mistyped fields.
    pub fn decode(body: &[u8]) -> Result<Message, serde_json::Error> {
        serde_json::from_slice(body)
    }
}

/// One frame: the 4-byte big-endian length, then `value` as JSON.
#[must_use]
pub fn frame(value: &impl Serialize) -> Vec<u8> {
    // Plain data with string keys: serializing cannot fail.
    let body = serde_json::to_vec(value).unwrap_or_default();
    let len = u32::try_from(body.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// Why a byte stream is not a sequence of frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// A length of 0.
    Empty,
    /// A length over [`MAX_FRAME`].
    TooLarge(u32),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::Empty => f.write_str("an empty frame"),
            FrameError::TooLarge(n) => write!(f, "a frame of {n} bytes"),
        }
    }
}

/// Splits a byte stream into frame bodies. A header announcing an empty or oversized frame is an
/// error at once, so at most one frame's bytes (plus one read) are ever buffered.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    /// An empty decoder.
    #[must_use]
    pub fn new() -> FrameDecoder {
        FrameDecoder::default()
    }

    /// Appends bytes read from the stream.
    ///
    /// # Errors
    /// The next frame's header is invalid.
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), FrameError> {
        self.buf.extend_from_slice(bytes);
        self.check().map(drop)
    }

    /// The length of the frame at the front, once its header is in.
    fn check(&self) -> Result<Option<usize>, FrameError> {
        let Some(head) = self.buf.first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*head);
        let n = usize::try_from(len).unwrap_or(usize::MAX);
        if n == 0 {
            Err(FrameError::Empty)
        } else if n > MAX_FRAME {
            Err(FrameError::TooLarge(len))
        } else {
            Ok(Some(n))
        }
    }

    /// The next complete frame body, if one is in.
    ///
    /// # Errors
    /// A frame header is invalid.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, FrameError> {
        let Some(n) = self.check()? else {
            return Ok(None);
        };
        if self.buf.len() < 4 + n {
            return Ok(None);
        }
        let rest = self.buf.split_off(4 + n);
        let mut body = std::mem::replace(&mut self.buf, rest);
        body.drain(..4);
        // The header of the frame after it is checked now, so a bad one is caught early.
        self.check()?;
        Ok(Some(body))
    }

    /// Bytes buffered that are not yet a whole frame.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Battery, End, FrameDecoder, FrameError, Greeting, HoldSpec, Limit, MAX_FRAME, Message,
        PROTO, Refusal, Request, Status, StatusHold, frame, truncate_name,
    };
    use caffeinate2_sys::system::ThermalLevel;

    fn golden(name: &str) -> String {
        let path = format!(
            "{}/tests/golden/helper_proto/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    fn json(v: &impl serde::Serialize) -> String {
        serde_json::to_string(v).unwrap()
    }

    fn status() -> Status {
        Status {
            sleep_disabled: Some(true),
            owned: true,
            battery: Battery::Percent(73),
            draining: false,
            thermal: ThermalLevel::Nominal,
            error: None,
            unsupported: false,
            holds: vec![
                StatusHold {
                    id: 3,
                    paused: None,
                    since: 1_763_781_600,
                    uid: 501,
                    client_pid: 33_118,
                    pid: Some(81_734),
                    deadline: None,
                    floor: 15,
                    thermal: true,
                    resume: false,
                    name: "Claude Code".to_owned(),
                    program: Some("app:com.anthropic.claudefordesktop".to_owned()),
                },
                StatusHold {
                    id: 4,
                    paused: Some(Limit::Battery),
                    since: 1_763_781_900,
                    uid: 501,
                    client_pid: 40_211,
                    pid: None,
                    deadline: Some(1_763_785_500),
                    floor: 20,
                    thermal: true,
                    resume: true,
                    name: "make".to_owned(),
                    program: None,
                },
            ],
        }
    }

    // Every message kind, one JSON object per line, matches the golden and decodes back.
    #[test]
    fn messages_golden() {
        let spec = HoldSpec {
            deadline: Some(3_600),
            floor: 20,
            thermal: true,
            resume: true,
            on_behalf_of: Some(81_734),
            name: Some("Claude Code".to_owned()),
            program: Some("app:com.anthropic.claudefordesktop".to_owned()),
        };
        let requests = [
            Request::Acquire {
                hold: 1,
                spec: HoldSpec::default(),
            },
            Request::Acquire {
                hold: 2,
                spec: spec.clone(),
            },
            Request::Update { hold: 2, spec },
            Request::Release { hold: 1 },
            Request::Status,
            Request::SubscribeStatus,
        ];
        let messages = [
            Message::Hello(Greeting {
                proto: PROTO,
                version: "1.0.0".to_owned(),
                build: "1.0.0+0123456789abcdef0123456789abcdef".to_owned(),
                instance: "prod".to_owned(),
            }),
            Message::Ok { hold: 1 },
            Message::State {
                hold: 1,
                paused: None,
            },
            Message::State {
                hold: 2,
                paused: Some(Limit::Battery),
            },
            Message::Ended {
                hold: 1,
                reason: End::Deadline,
            },
            Message::Ended {
                hold: 2,
                reason: End::Error("set-failed".to_owned()),
            },
            Refusal::Battery.message(Some(3)),
            Refusal::BadRequest.message(None),
            Message::Status(status()),
        ];
        let mut text = String::new();
        for r in &requests {
            text.push_str(&json(r));
            text.push('\n');
            assert_eq!(&Request::decode(json(r).as_bytes()).unwrap(), r);
        }
        for m in &messages {
            text.push_str(&json(m));
            text.push('\n');
            assert_eq!(&Message::decode(json(m).as_bytes()).unwrap(), m);
        }
        assert_eq!(text, golden("frames.jsonl"));
    }

    // The daemon's decoder refuses anything outside the grammar.
    #[test]
    fn requests_out_of_the_grammar_are_bad() {
        let name65 = "x".repeat(65);
        let bad = [
            String::new(),
            "{}".to_owned(),
            "[]".to_owned(),
            r#"{"type":"hold"}"#.to_owned(),
            r#"{"type":"status","extra":1}"#.to_owned(),
            r#"{"type":"acquire","hold":1}"#.to_owned(),
            r#"{"type":"acquire","hold":-1,"spec":{}}"#.to_owned(),
            r#"{"type":"acquire","hold":1,"spec":{"floor":101}}"#.to_owned(),
            r#"{"type":"acquire","hold":1,"spec":{"floor":-1}}"#.to_owned(),
            r#"{"type":"acquire","hold":1,"spec":{"deadline":0}}"#.to_owned(),
            r#"{"type":"acquire","hold":1,"spec":{"deadline":31536001}}"#.to_owned(),
            r#"{"type":"acquire","hold":1,"spec":{"on_behalf_of":0}}"#.to_owned(),
            r#"{"type":"acquire","hold":1,"spec":{"on_behalf_of":99999}}"#.to_owned(),
            r#"{"type":"acquire","hold":1,"spec":{"name":""}}"#.to_owned(),
            r#"{"type":"acquire","hold":1,"spec":{"name":"a\nb"}}"#.to_owned(),
            format!(r#"{{"type":"acquire","hold":1,"spec":{{"name":"{name65}"}}}}"#),
            r#"{"type":"acquire","hold":1,"spec":{"program":""}}"#.to_owned(),
            r#"{"type":"acquire","hold":1,"spec":{"program":"cmd:a\u0007"}}"#.to_owned(),
            format!(
                r#"{{"type":"acquire","hold":1,"spec":{{"program":"cmd:{}"}}}}"#,
                "x".repeat(253)
            ),
            r#"{"type":"acquire","hold":1,"spec":{"colour":"red"}}"#.to_owned(),
            r#"{"type":"release","hold":1,"hold":2}"#.to_owned(),
            r#"{"type":"status"} x"#.to_owned(),
        ];
        for b in &bad {
            assert!(Request::decode(b.as_bytes()).is_err(), "{b}");
        }
        let ok = [
            r#"{"type":"acquire","hold":1,"spec":{}}"#,
            r#"{"type":"acquire","hold":1,"spec":{"deadline":31536000,"floor":0,"name":"é"}}"#,
            r#"{"type":"acquire","hold":1,"spec":{"program":"app:com.tinyspeck.slackmacgap"}}"#,
            r#"{"hold":7,"type":"release"}"#,
        ];
        for o in ok {
            assert!(Request::decode(o.as_bytes()).is_ok(), "{o}");
        }
    }

    // A newer server's additions are ignored: unknown fields, message types and end reasons.
    #[test]
    fn clients_ignore_what_a_newer_server_adds() {
        let m = Message::decode(br#"{"type":"ok","hold":1,"later":true}"#).unwrap();
        assert_eq!(m, Message::Ok { hold: 1 });
        let m = Message::decode(br#"{"type":"weather","sunny":true}"#).unwrap();
        assert_eq!(m, Message::Unknown);
        let m = Message::decode(br#"{"type":"ended","hold":1,"reason":"meteor"}"#).unwrap();
        assert_eq!(
            m,
            Message::Ended {
                hold: 1,
                reason: End::Error("meteor".to_owned())
            }
        );
        assert!(Message::decode(b"CAFFEINATE2-HELPER 1").is_err());
    }

    // Frames: a 4-byte big-endian length, then the body; split reads are joined; an empty or
    // oversized length is refused from its header, before its body is buffered.
    #[test]
    fn frames_are_length_prefixed_and_bounded() {
        let a = frame(&Request::Status);
        let b = frame(&Request::Release { hold: 9 });
        assert_eq!(&a[..4], &u32::try_from(a.len() - 4).unwrap().to_be_bytes());
        let mut stream = a.clone();
        stream.extend_from_slice(&b);
        let mut d = FrameDecoder::new();
        for chunk in stream.chunks(3) {
            d.push(chunk).unwrap();
        }
        assert_eq!(d.next_frame().unwrap().unwrap(), a[4..]);
        assert_eq!(d.next_frame().unwrap().unwrap(), b[4..]);
        assert_eq!(d.next_frame().unwrap(), None);
        assert_eq!(d.pending(), 0);

        let mut d = FrameDecoder::new();
        assert_eq!(d.push(&[0, 0, 0, 0]), Err(FrameError::Empty));
        let mut d = FrameDecoder::new();
        let big = u32::try_from(MAX_FRAME + 1).unwrap();
        assert_eq!(d.push(&big.to_be_bytes()), Err(FrameError::TooLarge(big)));
        // The old line protocol's greeting is not a frame: "CAFF" is a 1.1 GB length.
        let mut d = FrameDecoder::new();
        assert!(d.push(b"CAFFEINATE2-HELPER 1 version=1.0.0\n").is_err());
        // A bad header right behind a good frame is caught with that frame, so a batch read at
        // once is refused whole.
        let mut d = FrameDecoder::new();
        let mut two = a.clone();
        two.extend_from_slice(&[0xff, 0xff, 0xff, 0xff]);
        d.push(&two).unwrap();
        assert!(d.next_frame().is_err());
        let max = u32::try_from(MAX_FRAME).unwrap();
        let mut d = FrameDecoder::new();
        d.push(&max.to_be_bytes()).unwrap();
        assert_eq!(d.next_frame().unwrap(), None);
    }

    #[test]
    fn names_are_cut_at_a_char_boundary() {
        assert_eq!(truncate_name("abc"), "abc");
        let s = format!("{}é", "a".repeat(63));
        assert_eq!(truncate_name(&s), "a".repeat(63));
        assert!(HoldSpec::default().valid());
    }
}
