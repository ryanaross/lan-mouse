use input_event::{Event as InputEvent, KeyboardEvent, PointerEvent};
use num_enum::{IntoPrimitive, TryFromPrimitive, TryFromPrimitiveError};
use paste::paste;
use std::{
    fmt::{Debug, Display, Formatter},
    mem::size_of,
};
use thiserror::Error;

/// defines the maximum size an encoded *input* event can take up
/// this is currently the pointer motion event
/// type: u8, time: u32, dx: f64, dy: f64
pub const MAX_EVENT_SIZE: usize = size_of::<u8>() + size_of::<u32>() + 2 * size_of::<f64>();

/// maximum number of UTF-8 bytes carried by a legacy single-shot
/// [`ProtoEvent::ClipboardText`]. Sends now go through [`ProtoEvent::ClipboardChunk`]
/// instead (no size cap), but this bounds the decode of a `ClipboardText`
/// datagram for back-compat.
pub const MAX_CLIPBOARD_BYTES: usize = 16 * 1024;

/// maximum number of payload bytes carried by a single
/// [`ProtoEvent::ClipboardChunk`]. Kept well under a typical path MTU (~1400 B)
/// so a chunk datagram is never IP-fragmented: `1 tag + 3×u16 headers + u16 len
/// + 1024 payload + DTLS/UDP/IP overhead` stays comfortably below the MTU.
pub const MAX_CHUNK_BYTES: usize = 1024;

/// upper bound on a reassembled clipboard transfer (sum of all chunk payloads).
/// Guards the receiver against unbounded buffering; transfers over this are
/// dropped.
pub const MAX_CLIPBOARD_TOTAL_BYTES: usize = 1024 * 1024;

/// maximum size of any encoded message on the wire. The legacy clipboard event
/// (tag + u32 length + payload) dominates; the receive buffers are sized to
/// this so a single datagram always holds one complete message (a chunk message
/// is far smaller).
pub const MAX_MESSAGE_SIZE: usize = 1 + size_of::<u32>() + MAX_CLIPBOARD_BYTES;

/// error type for protocol violations
#[derive(Debug, Error)]
pub enum ProtocolError {
    /// event type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidEventId(#[from] TryFromPrimitiveError<EventType>),
    /// position type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidPosition(#[from] TryFromPrimitiveError<Position>),
    /// datagram ended before all expected fields were read
    #[error("unexpected end of message")]
    UnexpectedEof,
    /// a length-prefixed field claimed more bytes than are allowed / present
    #[error("invalid payload length: `{0}`")]
    InvalidLength(usize),
    /// clipboard payload was not valid UTF-8
    #[error("clipboard text is not valid utf-8")]
    InvalidUtf8,
}

/// Position of a client
#[derive(Clone, Copy, Debug, Eq, PartialEq, TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Display for Position {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

/// main lan-mouse protocol event type
#[derive(Clone, Debug)]
pub enum ProtoEvent {
    /// notify a client that the cursor entered its region at the given edge.
    /// The `f32` is the normalized position (0.0–1.0) along that edge where the
    /// cursor crossed (vertical fraction for Left/Right, horizontal for
    /// Top/Bottom), so the receiver can place the cursor at the crossing point
    /// instead of resuming its last position.
    /// [`ProtoEvent::Ack`] with the same serial is used for synchronization between devices
    Enter(Position, f32),
    /// notify a client that the cursor left its region
    /// [`ProtoEvent::Ack`] with the same serial is used for synchronization between devices
    Leave(u32),
    /// acknowledge of an [`ProtoEvent::Enter`] or [`ProtoEvent::Leave`] event
    Ack(u32),
    /// Input event
    Input(InputEvent),
    /// Ping event for tracking unresponsive clients.
    /// A client has to respond with [`ProtoEvent::Pong`].
    Ping,
    /// Response to [`ProtoEvent::Ping`], true if emulation is enabled / available
    Pong(bool),
    /// Build identification for the sending peer. Sent by the
    /// connect side once after the connection authenticates, and
    /// echoed back by the listen side in reply, so each end can
    /// display the peer's build hash and warn (soft) on mismatch.
    /// `commit` is the 8-byte ASCII short commit hash from
    /// `shadow_rs`'s `SHORT_COMMIT`. Old peers that don't
    /// recognize the event type silently skip it per the
    /// forward-compat handling in the receive loop.
    Hello { commit: [u8; 8] },
    /// Plain-text clipboard contents pushed to the peer in a single datagram.
    /// Legacy path, kept for back-compat decode; capped at
    /// [`MAX_CLIPBOARD_BYTES`]. New sends use [`ProtoEvent::ClipboardChunk`].
    ClipboardText(String),
    /// One fragment of a chunked clipboard transfer. Text is split into
    /// `total` pieces of ≤[`MAX_CHUNK_BYTES`] raw bytes (arbitrary byte
    /// boundaries — validity is only required for the reassembled whole),
    /// each tagged with a per-transfer `id` and its `index`. The receiver
    /// reassembles by `id` and validates UTF-8 once complete. Best-effort:
    /// a dropped fragment just means that transfer didn't land.
    ClipboardChunk {
        id: u16,
        index: u16,
        total: u16,
        data: Vec<u8>,
    },
}

impl Display for ProtoEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoEvent::Enter(s, frac) => write!(f, "Enter({s} @ {frac:.2})"),
            ProtoEvent::Leave(s) => write!(f, "Leave({s})"),
            ProtoEvent::Ack(s) => write!(f, "Ack({s})"),
            ProtoEvent::Input(e) => write!(f, "{e}"),
            ProtoEvent::Ping => write!(f, "ping"),
            ProtoEvent::Pong(alive) => {
                write!(
                    f,
                    "pong: {}",
                    if *alive { "alive" } else { "not available" }
                )
            }
            ProtoEvent::Hello { commit } => {
                let s = std::str::from_utf8(commit).unwrap_or("????????");
                write!(f, "Hello({s})")
            }
            // never log the contents — clipboard text may be sensitive
            ProtoEvent::ClipboardText(s) => write!(f, "clipboard({} bytes)", s.len()),
            ProtoEvent::ClipboardChunk {
                index, total, data, ..
            } => write!(
                f,
                "clipboard-chunk {}/{} ({} bytes)",
                index + 1,
                total,
                data.len()
            ),
        }
    }
}

#[derive(TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum EventType {
    PointerMotion,
    PointerButton,
    PointerAxis,
    PointerAxisValue120,
    KeyboardKey,
    KeyboardModifiers,
    Ping,
    Pong,
    Enter,
    Leave,
    Ack,
    Hello,
    ClipboardText,
    ClipboardChunk,
}

impl ProtoEvent {
    fn event_type(&self) -> EventType {
        match self {
            ProtoEvent::Input(e) => match e {
                InputEvent::Pointer(p) => match p {
                    PointerEvent::Motion { .. } => EventType::PointerMotion,
                    PointerEvent::Button { .. } => EventType::PointerButton,
                    PointerEvent::Axis { .. } => EventType::PointerAxis,
                    PointerEvent::AxisDiscrete120 { .. } => EventType::PointerAxisValue120,
                },
                InputEvent::Keyboard(k) => match k {
                    KeyboardEvent::Key { .. } => EventType::KeyboardKey,
                    KeyboardEvent::Modifiers { .. } => EventType::KeyboardModifiers,
                },
            },
            ProtoEvent::Ping => EventType::Ping,
            ProtoEvent::Pong(_) => EventType::Pong,
            ProtoEvent::Enter(..) => EventType::Enter,
            ProtoEvent::Leave(_) => EventType::Leave,
            ProtoEvent::Ack(_) => EventType::Ack,
            ProtoEvent::Hello { .. } => EventType::Hello,
            ProtoEvent::ClipboardText(_) => EventType::ClipboardText,
            ProtoEvent::ClipboardChunk { .. } => EventType::ClipboardChunk,
        }
    }
}

impl ProtoEvent {
    /// Decode a single message from the bytes of one received datagram.
    /// `buf` must be exactly the received datagram (its length matters —
    /// the clipboard payload is length-prefixed). A malformed or truncated
    /// datagram returns `Err`, which the receive loops treat as "skip",
    /// keeping the protocol forward-compatible and robust to short packets.
    pub fn decode(buf: &[u8]) -> Result<Self, ProtocolError> {
        let mut buf = buf;
        let event_type = decode_u8(&mut buf)?;
        match EventType::try_from(event_type)? {
            EventType::PointerMotion => {
                Ok(Self::Input(InputEvent::Pointer(PointerEvent::Motion {
                    time: decode_u32(&mut buf)?,
                    dx: decode_f64(&mut buf)?,
                    dy: decode_f64(&mut buf)?,
                })))
            }
            EventType::PointerButton => {
                Ok(Self::Input(InputEvent::Pointer(PointerEvent::Button {
                    time: decode_u32(&mut buf)?,
                    button: decode_u32(&mut buf)?,
                    state: decode_u32(&mut buf)?,
                })))
            }
            EventType::PointerAxis => Ok(Self::Input(InputEvent::Pointer(PointerEvent::Axis {
                time: decode_u32(&mut buf)?,
                axis: decode_u8(&mut buf)?,
                value: decode_f64(&mut buf)?,
            }))),
            EventType::PointerAxisValue120 => Ok(Self::Input(InputEvent::Pointer(
                PointerEvent::AxisDiscrete120 {
                    axis: decode_u8(&mut buf)?,
                    value: decode_i32(&mut buf)?,
                },
            ))),
            EventType::KeyboardKey => Ok(Self::Input(InputEvent::Keyboard(KeyboardEvent::Key {
                time: decode_u32(&mut buf)?,
                key: decode_u32(&mut buf)?,
                state: decode_u8(&mut buf)?,
            }))),
            EventType::KeyboardModifiers => Ok(Self::Input(InputEvent::Keyboard(
                KeyboardEvent::Modifiers {
                    depressed: decode_u32(&mut buf)?,
                    latched: decode_u32(&mut buf)?,
                    locked: decode_u32(&mut buf)?,
                    group: decode_u32(&mut buf)?,
                },
            ))),
            EventType::Ping => Ok(Self::Ping),
            EventType::Pong => Ok(Self::Pong(decode_u8(&mut buf)? != 0)),
            EventType::Enter => {
                let pos = decode_u8(&mut buf)?.try_into()?;
                let frac = decode_f32(&mut buf)?;
                Ok(Self::Enter(pos, frac))
            }
            EventType::Leave => Ok(Self::Leave(decode_u32(&mut buf)?)),
            EventType::Ack => Ok(Self::Ack(decode_u32(&mut buf)?)),
            EventType::Hello => {
                let mut commit = [0u8; 8];
                for b in commit.iter_mut() {
                    *b = decode_u8(&mut buf)?;
                }
                Ok(Self::Hello { commit })
            }
            EventType::ClipboardText => {
                let len = decode_u32(&mut buf)? as usize;
                if len > MAX_CLIPBOARD_BYTES || len > buf.len() {
                    return Err(ProtocolError::InvalidLength(len));
                }
                let text = std::str::from_utf8(&buf[..len])
                    .map_err(|_| ProtocolError::InvalidUtf8)?
                    .to_owned();
                Ok(Self::ClipboardText(text))
            }
            EventType::ClipboardChunk => {
                let id = decode_u16(&mut buf)?;
                let index = decode_u16(&mut buf)?;
                let total = decode_u16(&mut buf)?;
                let len = decode_u16(&mut buf)? as usize;
                if len > MAX_CHUNK_BYTES || len > buf.len() {
                    return Err(ProtocolError::InvalidLength(len));
                }
                let data = buf[..len].to_vec();
                Ok(Self::ClipboardChunk {
                    id,
                    index,
                    total,
                    data,
                })
            }
        }
    }
}

impl ProtoEvent {
    /// Encode the event to a fresh buffer ready to send as one datagram.
    /// Fixed-size variants stay tiny (≤ [`MAX_EVENT_SIZE`]); only
    /// [`ProtoEvent::ClipboardText`] grows, and it is truncated to
    /// [`MAX_CLIPBOARD_BYTES`] on a UTF-8 char boundary.
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(MAX_EVENT_SIZE);
        buf.push(self.event_type() as u8);
        match self {
            ProtoEvent::Input(event) => match event {
                InputEvent::Pointer(p) => match p {
                    PointerEvent::Motion { time, dx, dy } => {
                        buf.extend_from_slice(&time.to_be_bytes());
                        buf.extend_from_slice(&dx.to_be_bytes());
                        buf.extend_from_slice(&dy.to_be_bytes());
                    }
                    PointerEvent::Button {
                        time,
                        button,
                        state,
                    } => {
                        buf.extend_from_slice(&time.to_be_bytes());
                        buf.extend_from_slice(&button.to_be_bytes());
                        buf.extend_from_slice(&state.to_be_bytes());
                    }
                    PointerEvent::Axis { time, axis, value } => {
                        buf.extend_from_slice(&time.to_be_bytes());
                        buf.push(*axis);
                        buf.extend_from_slice(&value.to_be_bytes());
                    }
                    PointerEvent::AxisDiscrete120 { axis, value } => {
                        buf.push(*axis);
                        buf.extend_from_slice(&value.to_be_bytes());
                    }
                },
                InputEvent::Keyboard(k) => match k {
                    KeyboardEvent::Key { time, key, state } => {
                        buf.extend_from_slice(&time.to_be_bytes());
                        buf.extend_from_slice(&key.to_be_bytes());
                        buf.push(*state);
                    }
                    KeyboardEvent::Modifiers {
                        depressed,
                        latched,
                        locked,
                        group,
                    } => {
                        buf.extend_from_slice(&depressed.to_be_bytes());
                        buf.extend_from_slice(&latched.to_be_bytes());
                        buf.extend_from_slice(&locked.to_be_bytes());
                        buf.extend_from_slice(&group.to_be_bytes());
                    }
                },
            },
            ProtoEvent::Ping => {}
            ProtoEvent::Pong(alive) => buf.push(*alive as u8),
            ProtoEvent::Enter(pos, frac) => {
                buf.push(*pos as u8);
                buf.extend_from_slice(&frac.to_be_bytes());
            }
            ProtoEvent::Leave(serial) => buf.extend_from_slice(&serial.to_be_bytes()),
            ProtoEvent::Ack(serial) => buf.extend_from_slice(&serial.to_be_bytes()),
            ProtoEvent::Hello { commit } => buf.extend_from_slice(commit),
            ProtoEvent::ClipboardText(text) => {
                let max = text.len().min(MAX_CLIPBOARD_BYTES);
                let len = floor_char_boundary(text, max);
                buf.extend_from_slice(&(len as u32).to_be_bytes());
                buf.extend_from_slice(&text.as_bytes()[..len]);
            }
            ProtoEvent::ClipboardChunk {
                id,
                index,
                total,
                data,
            } => {
                buf.extend_from_slice(&id.to_be_bytes());
                buf.extend_from_slice(&index.to_be_bytes());
                buf.extend_from_slice(&total.to_be_bytes());
                let len = data.len().min(MAX_CHUNK_BYTES);
                buf.extend_from_slice(&(len as u16).to_be_bytes());
                buf.extend_from_slice(&data[..len]);
            }
        }
        buf
    }
}

/// Largest index `<= max` that lands on a UTF-8 char boundary of `s`.
/// (`str::floor_char_boundary` is still unstable.)
fn floor_char_boundary(s: &str, max: usize) -> usize {
    if max >= s.len() {
        return s.len();
    }
    let mut i = max;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

macro_rules! decode_impl {
    ($t:ty) => {
        paste! {
            fn [<decode_ $t>](data: &mut &[u8]) -> Result<$t, ProtocolError> {
                if data.len() < size_of::<$t>() {
                    return Err(ProtocolError::UnexpectedEof);
                }
                let (int_bytes, rest) = data.split_at(size_of::<$t>());
                *data = rest;
                Ok($t::from_be_bytes(int_bytes.try_into().unwrap()))
            }
        }
    };
}

decode_impl!(u8);
decode_impl!(u16);
decode_impl!(u32);
decode_impl!(i32);
decode_impl!(f32);
decode_impl!(f64);

#[cfg(test)]
mod tests {
    use super::*;
    use input_event::{Event, KeyboardEvent, PointerEvent};

    /// Encode then decode, asserting a fixed-size event stays within the
    /// small input-event ceiling.
    fn roundtrip(ev: &ProtoEvent) -> ProtoEvent {
        let buf = ev.encode();
        assert!(
            buf.len() <= MAX_EVENT_SIZE,
            "encoded `{ev}` is {} bytes, over MAX_EVENT_SIZE {MAX_EVENT_SIZE}",
            buf.len()
        );
        ProtoEvent::decode(&buf).expect("decodable")
    }

    #[test]
    fn roundtrips_every_variant() {
        // ProtoEvent isn't PartialEq, so compare via Display (lossless for
        // these variants); the numeric-critical ones get explicit checks below.
        let cases = [
            ProtoEvent::Enter(Position::Left, 0.5),
            ProtoEvent::Enter(Position::Bottom, 0.25),
            ProtoEvent::Leave(0xDEAD_BEEF),
            ProtoEvent::Ack(42),
            ProtoEvent::Ping,
            ProtoEvent::Pong(true),
            ProtoEvent::Pong(false),
            ProtoEvent::Hello {
                commit: *b"abcd1234",
            },
            ProtoEvent::Input(Event::Pointer(PointerEvent::Motion {
                time: 7,
                dx: 12.5,
                dy: -3.25,
            })),
            ProtoEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 1,
                button: 0x110, // BTN_LEFT
                state: 1,
            })),
            ProtoEvent::Input(Event::Pointer(PointerEvent::Axis {
                time: 2,
                axis: 1,
                value: -9.0,
            })),
            ProtoEvent::Input(Event::Pointer(PointerEvent::AxisDiscrete120 {
                axis: 0,
                value: -120,
            })),
            ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 3,
                key: 30,
                state: 1,
            })),
            ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 1,
                latched: 2,
                locked: 3,
                group: 4,
            })),
        ];
        for ev in cases {
            let decoded = roundtrip(&ev);
            assert_eq!(format!("{decoded}"), format!("{ev}"), "mismatch for `{ev}`");
        }
    }

    #[test]
    fn motion_f64_values_survive_exactly() {
        let ev = ProtoEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 99,
            dx: 1.0e-9,
            dy: 123456.789,
        }));
        match roundtrip(&ev) {
            ProtoEvent::Input(Event::Pointer(PointerEvent::Motion { time, dx, dy })) => {
                assert_eq!(time, 99);
                assert_eq!(dx, 1.0e-9);
                assert_eq!(dy, 123456.789);
            }
            other => panic!("expected motion, got `{other}`"),
        }
    }

    #[test]
    fn negative_axis120_survives() {
        let ev = ProtoEvent::Input(Event::Pointer(PointerEvent::AxisDiscrete120 {
            axis: 1,
            value: -240,
        }));
        match roundtrip(&ev) {
            ProtoEvent::Input(Event::Pointer(PointerEvent::AxisDiscrete120 { axis, value })) => {
                assert_eq!(axis, 1);
                assert_eq!(value, -240);
            }
            other => panic!("expected axis120, got `{other}`"),
        }
    }

    #[test]
    fn unknown_event_type_is_rejected() {
        // Byte 0 is the EventType discriminant. 0xFF is not a known type, so
        // decode must fail (the recv loops treat that as "skip", which keeps
        // the protocol forward-compatible) rather than silently mis-parse.
        let buf = [0xFFu8];
        assert!(ProtoEvent::decode(&buf).is_err());
    }

    /// Round-trip a clipboard event, returning the decoded string.
    fn clipboard_roundtrip(text: &str) -> String {
        let ev = ProtoEvent::ClipboardText(text.to_owned());
        let buf = ev.encode();
        assert!(
            buf.len() <= MAX_MESSAGE_SIZE,
            "encoded clipboard is {} bytes, over MAX_MESSAGE_SIZE {MAX_MESSAGE_SIZE}",
            buf.len()
        );
        match ProtoEvent::decode(&buf).expect("decodable") {
            ProtoEvent::ClipboardText(s) => s,
            other => panic!("expected clipboard, got `{other}`"),
        }
    }

    #[test]
    fn clipboard_text_roundtrips() {
        for case in [
            "",
            "hello",
            "a\tb\nc",
            "🦀 μ ß 日本語 — dash",
            &"x".repeat(1000),
        ] {
            assert_eq!(clipboard_roundtrip(case), case, "mismatch for {case:?}");
        }
    }

    #[test]
    fn clipboard_at_cap_survives() {
        // Exactly MAX_CLIPBOARD_BYTES of ASCII => no truncation.
        let text = "a".repeat(MAX_CLIPBOARD_BYTES);
        assert_eq!(clipboard_roundtrip(&text).len(), MAX_CLIPBOARD_BYTES);
    }

    #[test]
    fn clipboard_over_cap_truncates_on_char_boundary() {
        // Multi-byte chars straddling the cap must not produce invalid UTF-8:
        // "😀" is 4 bytes, so a buffer of them just past the cap forces a
        // boundary-aware truncation that still decodes cleanly.
        let text = "😀".repeat(MAX_CLIPBOARD_BYTES); // 4 * cap bytes
        let decoded = clipboard_roundtrip(&text);
        assert!(decoded.len() <= MAX_CLIPBOARD_BYTES);
        assert!(text.starts_with(&decoded), "truncation must be a prefix");
        // every retained byte is valid UTF-8 (decode would have errored otherwise)
        assert_eq!(decoded.len() % 4, 0, "must cut on a 4-byte-char boundary");
    }

    #[test]
    fn clipboard_chunk_roundtrips() {
        let data = (0..MAX_CHUNK_BYTES as u32)
            .map(|i| i as u8)
            .collect::<Vec<_>>();
        let ev = ProtoEvent::ClipboardChunk {
            id: 0xBEEF,
            index: 3,
            total: 9,
            data: data.clone(),
        };
        let buf = ev.encode();
        assert!(
            buf.len() <= MAX_MESSAGE_SIZE,
            "encoded chunk is {} bytes, over MAX_MESSAGE_SIZE {MAX_MESSAGE_SIZE}",
            buf.len()
        );
        match ProtoEvent::decode(&buf).expect("decodable") {
            ProtoEvent::ClipboardChunk {
                id,
                index,
                total,
                data: decoded,
            } => {
                assert_eq!(id, 0xBEEF);
                assert_eq!(index, 3);
                assert_eq!(total, 9);
                assert_eq!(decoded, data);
            }
            other => panic!("expected chunk, got `{other}`"),
        }
    }

    #[test]
    fn clipboard_chunk_bogus_length_is_rejected() {
        // tag + id + index + total + u16 length claiming 500 bytes, no payload.
        let mut buf = vec![EventType::ClipboardChunk as u8];
        buf.extend_from_slice(&1u16.to_be_bytes()); // id
        buf.extend_from_slice(&0u16.to_be_bytes()); // index
        buf.extend_from_slice(&1u16.to_be_bytes()); // total
        buf.extend_from_slice(&500u16.to_be_bytes()); // len, but no data
        assert!(ProtoEvent::decode(&buf).is_err());
    }

    #[test]
    fn clipboard_bogus_length_is_rejected() {
        // tag + u32 length claiming 1000 bytes, but no payload present.
        let mut buf = vec![EventType::ClipboardText as u8];
        buf.extend_from_slice(&1000u32.to_be_bytes());
        assert!(ProtoEvent::decode(&buf).is_err());
    }
}
