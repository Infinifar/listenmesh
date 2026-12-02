//! UniFFI declarations for the wire model owned by `lmp-core`.

use lmp_core::drift::Correction;
use lmp_core::message::{
    Caps, ClientId, ClientMessage, ClockRequest, Content, Extension, Fingerprint, Hello,
    HostChangeReason, HostChanged, HostMode, Intent, Member, PlayAction, PlaybackState, Probe,
    ProbeReply, ProbeTransport, Profile, QueueChanged, QueueEntry, ReportDrift, Resync, RoomId,
    ServerMessage, ServerRestarting, SetReady, Snapshot, Suggest, Timeline, VersionRange, Welcome,
};
use lmp_core::time::{Epoch, HostTime, PosMs, Rate, Rev};

use crate::LmpError;

macro_rules! primitive_newtype {
    ($type:ident, $primitive:ty) => {
        uniffi::custom_type!($type, $primitive, {
            remote,
            lower: |value| value.0,
            try_lift: |value| Ok($type(value)),
        });
    };
}

primitive_newtype!(Epoch, u64);
primitive_newtype!(Rev, u64);
primitive_newtype!(HostTime, u64);
primitive_newtype!(PosMs, u64);
primitive_newtype!(Rate, u32);
primitive_newtype!(RoomId, String);

/// Two big-endian words preserving all 16 bytes of an opaque client identifier.
#[derive(Debug, uniffi::Record)]
pub struct ClientIdParts {
    high: u64,
    low: u64,
}

uniffi::custom_type!(ClientId, ClientIdParts, {
    remote,
    lower: |value| {
        let (parts, _) = value.0.as_chunks::<8>();
        ClientIdParts {
            high: u64::from_be_bytes(parts[0]),
            low: u64::from_be_bytes(parts[1]),
        }
    },
    try_lift: |value| {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&value.high.to_be_bytes());
        bytes[8..].copy_from_slice(&value.low.to_be_bytes());
        Ok(ClientId(bytes))
    },
});

/// Make a client identifier from its 16 bytes in wire order.
/// # Errors
/// Returns [`LmpError::InvalidClientId`] for any other length.
#[uniffi::export]
pub fn client_id_from_bytes(bytes: Vec<u8>) -> Result<ClientId, LmpError> {
    Ok(ClientId(
        bytes.try_into().map_err(|_| LmpError::InvalidClientId)?,
    ))
}

/// Return the 16 bytes of a client identifier in wire order.
#[uniffi::export]
pub fn client_id_to_bytes(client_id: ClientId) -> Vec<u8> {
    client_id.0.to_vec()
}

/// A message sent by a client.
#[uniffi::remote(Enum)]
enum ClientMessage {
    Extension(Extension),
    Hello(Hello),
    Probe(Probe),
    SetReady(SetReady),
    Suggest(Suggest),
    Intent(Intent),
    ReportDrift(ReportDrift),
}

/// First message from a client joining a room.
#[uniffi::remote(Record)]
struct Hello {
    client_id: ClientId,
    caps: Caps,
    clock_req: ClockRequest,
}

/// Clock probe with a sequence number and local monotonic send time in nanoseconds.
#[uniffi::remote(Record)]
struct Probe {
    seq: u32,
    t0: u64,
}

/// Playback readiness and optional buffer horizon in milliseconds.
#[uniffi::remote(Record)]
struct SetReady {
    ready: bool,
    buffered_until: Option<PosMs>,
}

/// Queue suggestion with a client-chosen sequence number.
#[uniffi::remote(Record)]
struct Suggest {
    track: Content,
    client_seq: u32,
}

/// Playback command with an optional room-clock activation time in nanoseconds.
#[uniffi::remote(Record)]
struct Intent {
    action: PlayAction,
    at_host_time: Option<HostTime>,
}

/// The requested playback operation. Positions are milliseconds and rates are millionths.
#[uniffi::remote(Enum)]
enum PlayAction {
    Play,
    Pause,
    Seek { pos_ms: PosMs },
    SkipNext,
    SetRate { rate: Rate },
}

/// Measured and expected media positions in milliseconds.
#[uniffi::remote(Record)]
struct ReportDrift {
    seq: u32,
    local_pos_ms: PosMs,
    expected_pos_ms: PosMs,
}

/// A message sent by a server.
#[uniffi::remote(Enum)]
enum ServerMessage {
    Extension(Extension),
    Welcome(Welcome),
    ProbeReply(ProbeReply),
    Timeline(Timeline),
    QueueChanged(QueueChanged),
    HostChanged(HostChanged),
    Resync(Resync),
    ServerRestarting(ServerRestarting),
}

/// The complete room state assigned to a new connection.
#[uniffi::remote(Record)]
struct Welcome {
    epoch: Epoch,
    snapshot: Snapshot,
}

/// Probe echo and server receive and transmit timestamps in nanoseconds.
#[uniffi::remote(Record)]
struct ProbeReply {
    seq: u32,
    t0: u64,
    t1: HostTime,
    t2: HostTime,
}

/// A playback anchor in room-clock nanoseconds, media milliseconds and rate millionths.
#[uniffi::remote(Record)]
struct Timeline {
    base_host_time: HostTime,
    base_pos_ms: PosMs,
    rate: Rate,
    rev: Rev,
}

/// Full queue replacement, with the current track first.
#[uniffi::remote(Record)]
struct QueueChanged {
    tracks: Vec<QueueEntry>,
    rev: Rev,
}

/// The epoch and owner chosen for an authority transfer.
#[uniffi::remote(Record)]
struct HostChanged {
    epoch: Epoch,
    new_host: ClientId,
    reason: HostChangeReason,
}

/// The reason a new room host was selected.
#[uniffi::remote(Enum)]
enum HostChangeReason {
    HostSilent,
    HostLeft,
    Handoff,
    Reclaimed,
    ServerDecision,
}

/// Complete room state after a resync.
#[uniffi::remote(Record)]
struct Resync {
    snapshot: Snapshot,
}

/// Planned restart notice and minimum reconnect delay in milliseconds.
#[uniffi::remote(Record)]
struct ServerRestarting {
    retry_after_ms: u32,
}

/// Negotiation options supported by a client.
#[uniffi::remote(Record)]
struct Caps {
    versions: VersionRange,
    profiles: Vec<Profile>,
    host_modes: Vec<HostMode>,
    extensions: Vec<String>,
}

/// Inclusive range of supported wire versions.
#[uniffi::remote(Record)]
struct VersionRange {
    min: u16,
    max: u16,
}

/// The set of protocol features negotiated for a room.
#[uniffi::remote(Enum)]
enum Profile {
    ControlOnly,
    ControlRelay,
}

/// Ownership and authority model for a room.
#[uniffi::remote(Enum)]
enum HostMode {
    SingleHost,
    CoHost,
    Hostless,
}

/// Preferred probe channel and maximum probe frequency in hertz.
#[uniffi::remote(Record)]
struct ClockRequest {
    transport: ProbeTransport,
    max_probe_hz: u8,
}

/// Probe channel. Stream timing samples carry lower confidence.
#[uniffi::remote(Enum)]
enum ProbeTransport {
    Datagram,
    Stream,
}

/// An opaque media reference with optional duration and fingerprint.
#[uniffi::remote(Record)]
struct Content {
    provider: String,
    id: String,
    duration_hint: Option<u64>,
    fingerprint: Option<Fingerprint>,
}

/// Media fingerprint algorithm and bytes.
#[uniffi::remote(Record)]
struct Fingerprint {
    algorithm: String,
    value: Vec<u8>,
}

/// A media reference in a room queue.
#[uniffi::remote(Record)]
struct QueueEntry {
    entry_id: u64,
    content: Content,
    added_by: Option<ClientId>,
}

/// The current playback state of a room.
#[uniffi::remote(Enum)]
enum PlaybackState {
    Paused,
    Playing,
    Suspending,
}

/// A member's reported ability to play the current timeline.
#[uniffi::remote(Record)]
struct Member {
    client_id: ClientId,
    ready: bool,
    buffered_until: Option<PosMs>,
}

/// Complete room state, including its authority, timeline, queue and members.
#[uniffi::remote(Record)]
struct Snapshot {
    room: RoomId,
    profile: Profile,
    host_mode: HostMode,
    host: Option<ClientId>,
    state: PlaybackState,
    timeline: Timeline,
    queue: Vec<QueueEntry>,
    queue_rev: Rev,
    members: Vec<Member>,
}

/// A namespaced extension and its opaque bytes.
#[uniffi::remote(Record)]
struct Extension {
    name: String,
    payload: Vec<u8>,
}

/// A rate adjustment in millionths or a seek position in milliseconds.
#[uniffi::remote(Enum)]
enum Correction {
    None,
    Slew { rate_delta_micros: i32 },
    Seek { expected_pos: PosMs },
}
