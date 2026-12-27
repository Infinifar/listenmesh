//! Connection-local session state and playback timing for one room.

use std::cmp::Ordering;
use std::error::Error;
use std::fmt;

use lmp_core::clock::{Estimate, SampleError};
use lmp_core::codec::{CodecError, decode};
use lmp_core::message::{
    Caps, ClientEnvelope, ClientId, ClientMessage, ClockRequest, DRIFT_CANARY_EXTENSION, Envelope,
    Extension, Hello, HostChangeReason, HostMode, MEMBER_JOINED_EXTENSION, MEMBER_LEFT_EXTENSION,
    Member, PROTOCOL_VERSION, PlaybackState, ProbeReply, ProbeTransport, Profile, QueueEntry,
    RESYNC_REQUEST_EXTENSION, ReportDrift, RoomId, ServerEnvelope, ServerMessage, SetReady,
    Snapshot, Timeline, VersionRange,
};
use lmp_core::time::{Epoch, HostTime, PosMs, Rate, Rev};
use lmp_core::timeline::position_at;

use crate::probe::ProbeScheduler;
use crate::timeline::{PlaybackSchedule, PlaybackTimeline, state_from_rate};

/// Clock and playback safeguards triggered on the current connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionDiagnostics {
    /// The clock fit exceeded the allowed frequency skew and was limited.
    pub skew_limited: bool,
    /// A server timeline advertised an invalid playback rate.
    pub rate_rejected: bool,
}

/// A server message could not be accepted.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionError {
    /// An envelope could not be decoded.
    Decode(CodecError),
    /// A matching clock probe reply had invalid timing.
    Probe(SampleError),
    /// A decoded message violated a session invariant.
    InvalidMessage(&'static str),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(error) => write!(f, "invalid server envelope: {error}"),
            Self::Probe(error) => write!(f, "invalid clock probe reply: {error}"),
            Self::InvalidMessage(reason) => f.write_str(reason),
        }
    }
}

impl Error for SessionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::Probe(error) => Some(error),
            Self::InvalidMessage(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResyncState {
    Current,
    Needed,
    Requested,
}

// Repeated plays of the same song have different entry IDs. Metadata such
// as a revised duration hint does not start a new play.
pub(crate) fn head_identity(queue: &[QueueEntry]) -> Option<(u64, &str, &str)> {
    let head = queue.first()?;
    Some((head.entry_id, &head.content.provider, &head.content.id))
}

/// A group seek that the local media pipeline can now prepare.
///
/// Keep this value with the buffering operation. Use it to report readiness so
/// a completion for a superseded target cannot acknowledge a newer seek.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupSeek {
    /// Position to seek to and buffer from.
    pub target: PosMs,
    epoch: Epoch,
    rev: Rev,
}

/// A request for one device-clock measurement on the active timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriftCanary {
    seq: u32,
    epoch: Epoch,
    timeline_rev: Rev,
}

/// Rendered and expected positions evaluated at the same device presentation time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriftMeasurement {
    /// Source position represented by the output frame.
    pub rendered: PosMs,
    /// Position predicted by the room timeline at presentation.
    pub expected: PosMs,
    /// Estimated presentation time in the session's local monotonic clock.
    pub playback_at_ns: u64,
    /// Revision of the timeline used to produce the sample.
    pub timeline_rev: Rev,
}

/// Maintains the accepted state, clock mapping and playhead for one room.
///
/// Send Hello at connection start and provide complete received envelopes and
/// nondecreasing timestamps from the same local monotonic clock.
#[derive(Debug)]
pub struct Session {
    room: RoomId,
    client_id: ClientId,
    highest_epoch: Epoch,
    last_applied: Option<(Epoch, Rev)>,
    snapshot: Option<Snapshot>,
    awaiting_head_timeline: bool,
    playback: Option<PlaybackTimeline>,
    probes: ProbeScheduler,
    resync: ResyncState,
    restart_not_before_ns: Option<u64>,
    diagnostics: SessionDiagnostics,
    drift_canaries: bool,
    pending_canary: Option<DriftCanary>,
    last_drift_reply_at: Option<u64>,
}

impl Session {
    /// Creates a session that is waiting for its first Welcome.
    #[must_use]
    pub fn new(room: RoomId, client_id: ClientId) -> Self {
        Self::for_transport(room, client_id, ProbeTransport::Datagram)
    }

    pub(crate) fn for_transport(
        room: RoomId,
        client_id: ClientId,
        transport: ProbeTransport,
    ) -> Self {
        Self {
            room,
            client_id,
            highest_epoch: Epoch(0),
            last_applied: None,
            snapshot: None,
            awaiting_head_timeline: false,
            playback: None,
            probes: ProbeScheduler::for_transport(transport),
            resync: ResyncState::Current,
            restart_not_before_ns: None,
            diagnostics: SessionDiagnostics::default(),
            drift_canaries: false,
            pending_canary: None,
            last_drift_reply_at: None,
        }
    }

    /// Advertises support for canary replies from a device-clock media pipeline.
    #[must_use]
    pub fn with_drift_canary(mut self) -> Self {
        self.drift_canaries = true;
        self
    }

    /// Builds the first envelope for a control-only, single-host connection.
    #[must_use]
    pub fn hello(&self) -> ClientEnvelope {
        self.hello_with_extensions(&[])
    }

    pub(crate) fn hello_with_extensions(&self, extra: &[&str]) -> ClientEnvelope {
        let mut extensions = vec![
            RESYNC_REQUEST_EXTENSION.into(),
            MEMBER_JOINED_EXTENSION.into(),
            MEMBER_LEFT_EXTENSION.into(),
        ];
        extensions.extend(extra.iter().map(|name| String::from(*name)));
        if self.drift_canaries {
            extensions.push(DRIFT_CANARY_EXTENSION.into());
        }
        self.envelope(ClientMessage::Hello(Hello {
            client_id: self.client_id,
            caps: Caps {
                versions: VersionRange {
                    min: PROTOCOL_VERSION,
                    max: PROTOCOL_VERSION,
                },
                profiles: vec![Profile::ControlOnly],
                host_modes: vec![HostMode::SingleHost],
                extensions,
            },
            clock_req: ClockRequest {
                transport: self.probes.transport,
                max_probe_hz: 10,
            },
        }))
    }

    /// Prepares for a new connection while keeping the epoch and revision floor.
    pub fn rejoin(&mut self) {
        self.snapshot = None;
        self.awaiting_head_timeline = false;
        self.playback = None;
        self.probes.reset();
        self.resync = ResyncState::Current;
        self.restart_not_before_ns = None;
        self.diagnostics = SessionDiagnostics::default();
        self.pending_canary = None;
        self.last_drift_reply_at = None;
    }

    #[cfg(feature = "quic")]
    pub(crate) fn for_rejoin(&self) -> Self {
        Self {
            highest_epoch: self.highest_epoch,
            last_applied: self.last_applied,
            drift_canaries: self.drift_canaries,
            ..Self::new(self.room.clone(), self.client_id)
        }
    }

    pub(crate) fn client_id(&self) -> ClientId {
        self.client_id
    }

    pub(crate) fn room(&self) -> &RoomId {
        &self.room
    }

    /// Returns the last accepted room state, including any announced timeline.
    /// A queue update can precede its matching timeline. Use
    /// [`Self::playback_schedule`] to decide when to render the head.
    #[must_use]
    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.snapshot.as_ref()
    }

    pub(crate) fn playable_snapshot(&self) -> Option<&Snapshot> {
        self.snapshot
            .as_ref()
            .filter(|state| !self.awaiting_head_timeline && !state.queue.is_empty())
    }

    /// Returns the envelope epoch and revision of the current state, if joined.
    #[must_use]
    pub fn version(&self) -> Option<(Epoch, Rev)> {
        self.snapshot.as_ref()?;
        self.last_applied
    }

    /// Returns the safeguards triggered since joining this connection.
    #[must_use]
    pub const fn diagnostics(&self) -> SessionDiagnostics {
        self.diagnostics
    }

    /// Earliest reconnect time on the client clock after a restart notice.
    #[must_use]
    pub const fn restart_not_before_ns(&self) -> Option<u64> {
        self.restart_not_before_ns
    }

    fn postpone_reconnect(&mut self, retry_after_ms: u32, now_ns: u64) {
        let retry_at = now_ns.saturating_add(u64::from(retry_after_ms) * 1_000_000);
        self.restart_not_before_ns = self.restart_not_before_ns.max(Some(retry_at));
    }

    /// Receives one complete server envelope.
    ///
    /// A gap in state updates, or a decode failure after joining, requests a
    /// full snapshot. The last accepted state remains usable while waiting.
    ///
    /// # Errors
    ///
    /// Fails if decoding, session validation, or probe timing validation fails.
    pub fn receive(&mut self, bytes: &[u8], local_now_ns: u64) -> Result<(), SessionError> {
        if let Some(envelope) = self.decode_control(bytes)? {
            self.apply_envelope(envelope, local_now_ns)?;
        }
        Ok(())
    }

    pub(crate) fn decode_control(
        &mut self,
        bytes: &[u8],
    ) -> Result<Option<ServerEnvelope>, SessionError> {
        let envelope = decode::<ServerMessage>(bytes).map_err(|error| {
            self.require_resync();
            SessionError::Decode(error)
        })?;
        Ok((envelope.epoch >= self.highest_epoch).then_some(envelope))
    }

    // Report whether this frame was accepted, so ignored frames cannot reset
    // the WebSocket silence timer. A valid full snapshot can repeat a version.
    pub(crate) fn apply_envelope(
        &mut self,
        envelope: ServerEnvelope,
        local_now_ns: u64,
    ) -> Result<bool, SessionError> {
        let Envelope {
            epoch, rev, body, ..
        } = envelope;
        match body {
            ServerMessage::Welcome(welcome) => {
                if welcome.epoch != epoch {
                    return self.invalid("Welcome epoch does not match its envelope");
                }
                if self.snapshot.is_some() {
                    return self.invalid("unexpected Welcome on a joined connection");
                }
                self.replace_snapshot(welcome.snapshot, epoch, rev, local_now_ns)
            }
            ServerMessage::Resync(resync) => {
                if self.snapshot.is_none() {
                    return self.invalid("received Resync before Welcome");
                }
                self.replace_snapshot(resync.snapshot, epoch, rev, local_now_ns)
            }
            ServerMessage::ProbeReply(reply) => {
                self.receive_probe_reply(epoch, &reply, local_now_ns)
            }
            ServerMessage::Timeline(timeline) => {
                if timeline.rev != rev {
                    return self.invalid("Timeline revision does not match its envelope");
                }
                if self.accept_update(epoch, rev) {
                    self.validate_rate(timeline.rate)?;
                    let changed = self.apply_timeline(timeline, local_now_ns);
                    self.last_applied = Some((epoch, rev));
                    return Ok(changed);
                }
                Ok(false)
            }
            ServerMessage::QueueChanged(queue) => {
                if queue.rev != rev {
                    return self.invalid("QueueChanged revision does not match its envelope");
                }
                if self.accept_update(epoch, rev)
                    && let Some(snapshot) = &mut self.snapshot
                    && snapshot.queue_rev < rev
                {
                    if head_identity(&snapshot.queue) != head_identity(&queue.tracks) {
                        self.playback = None;
                        // A removed head's timeline is stale even across an empty
                        // queue. A Timeline at this same revision may already exist.
                        if !snapshot.queue.is_empty() {
                            self.awaiting_head_timeline = snapshot.timeline.rev < rev;
                        }
                    }
                    snapshot.queue = queue.tracks;
                    snapshot.queue_rev = rev;
                    self.last_applied = Some((epoch, rev));
                    return Ok(true);
                }
                Ok(false)
            }
            ServerMessage::HostChanged(change) => {
                if change.epoch != epoch {
                    return self.invalid("HostChanged epoch does not match its envelope");
                }
                if self.resync == ResyncState::Current
                    && let Some((old_epoch, old_rev)) = self.last_applied
                    && epoch > old_epoch
                    && old_rev.0.checked_add(1) == Some(rev.0)
                    && let Some(snapshot) = &mut self.snapshot
                    && snapshot
                        .members
                        .iter()
                        .any(|member| member.client_id == change.new_host)
                {
                    if change.reason == HostChangeReason::HostLeft
                        && let Some(previous) = snapshot.host
                    {
                        snapshot
                            .members
                            .retain(|member| member.client_id != previous);
                    }
                    snapshot.host = Some(change.new_host);
                    self.highest_epoch = epoch;
                    self.last_applied = Some((epoch, rev));
                    return Ok(true);
                } else if self.snapshot.is_some() {
                    self.observe_epoch(epoch);
                }
                Ok(false)
            }
            ServerMessage::Extension(extension) => {
                if extension.name == MEMBER_JOINED_EXTENSION {
                    return self.apply_member_joined(epoch, rev, &extension);
                }
                if extension.name == MEMBER_LEFT_EXTENSION {
                    return self.apply_member_left(epoch, rev, &extension);
                }
                if self.drift_canaries
                    && self.resync == ResyncState::Current
                    && self.version() == Some((epoch, rev))
                    && let Some(seq) = extension.drift_canary_seq()
                    && let Some(point) = self
                        .playback_schedule()
                        .and_then(|schedule| schedule.at(local_now_ns))
                    && point.state == PlaybackState::Playing
                {
                    self.pending_canary = Some(DriftCanary {
                        seq,
                        epoch,
                        timeline_rev: point.timeline.rev,
                    });
                    return Ok(true);
                }
                Ok(false)
            }
            ServerMessage::ServerRestarting(notice) => {
                if self.snapshot.is_some() && epoch == self.highest_epoch {
                    self.postpone_reconnect(notice.retry_after_ms, local_now_ns);
                    return Ok(true);
                }
                Ok(false)
            }
        }
    }

    fn accept_membership_update(&mut self, epoch: Epoch, rev: Rev) -> bool {
        self.accept_update(epoch, rev)
            && self
                .last_applied
                .is_some_and(|(_, applied_rev)| rev > applied_rev)
    }

    fn apply_member_joined(
        &mut self,
        epoch: Epoch,
        rev: Rev,
        extension: &Extension,
    ) -> Result<bool, SessionError> {
        if !self.accept_membership_update(epoch, rev) {
            return Ok(false);
        }
        let Some(client_id) = extension.joined_client_id() else {
            return self.invalid("member-joined payload must contain one client ID");
        };
        let Some(snapshot) = &mut self.snapshot else {
            return self.invalid("member joined before Welcome");
        };
        let mut insert_at = snapshot.members.len();
        for (index, member) in snapshot.members.iter().enumerate() {
            match member.client_id.cmp(&client_id) {
                Ordering::Equal => {
                    return self.invalid("member-joined update repeated an existing member");
                }
                Ordering::Greater => insert_at = insert_at.min(index),
                Ordering::Less => {}
            }
        }
        if snapshot.members.len() == snapshot.members.capacity() {
            // Each session retains its own roster. Leave half a roster of
            // spare capacity so admission updates can still amortize growth.
            let spare = snapshot.members.len().div_ceil(2).max(1);
            snapshot.members.reserve_exact(spare);
        }
        snapshot.members.insert(
            insert_at,
            Member {
                client_id,
                ready: false,
                buffered_until: None,
            },
        );
        self.last_applied = Some((epoch, rev));
        Ok(true)
    }

    fn apply_member_left(
        &mut self,
        epoch: Epoch,
        rev: Rev,
        extension: &Extension,
    ) -> Result<bool, SessionError> {
        if !self.accept_membership_update(epoch, rev) {
            return Ok(false);
        }
        let Some(client_id) = extension.left_client_id() else {
            return self.invalid("member-left payload must contain one client ID");
        };
        let Some(snapshot) = &mut self.snapshot else {
            return self.invalid("member left before Welcome");
        };
        if client_id == self.client_id || snapshot.host == Some(client_id) {
            return self.invalid("member-left update cannot remove the receiver or host");
        }
        let Some(index) = snapshot
            .members
            .iter()
            .position(|member| member.client_id == client_id)
        else {
            return self.invalid("member-left update named an absent member");
        };
        snapshot.members.remove(index);
        self.last_applied = Some((epoch, rev));
        Ok(true)
    }

    /// Takes the latest canary addressed to this device, if one was received.
    pub fn take_drift_canary(&mut self) -> Option<DriftCanary> {
        self.pending_canary.take()
    }

    /// Builds a reply from a recent measurement on the requested playing timeline.
    ///
    /// Reports are limited to one per ten seconds. A timeline change or a
    /// required resync invalidates measurements taken under the old state.
    pub fn drift_canary_reply(
        &mut self,
        request: DriftCanary,
        measurement: DriftMeasurement,
        local_now_ns: u64,
    ) -> Option<ClientEnvelope> {
        let (epoch, _) = self.version()?;
        let point = self.playback_schedule()?.at(local_now_ns)?;
        if self.resync != ResyncState::Current
            || epoch != request.epoch
            || point.state != PlaybackState::Playing
            || point.timeline.rev != request.timeline_rev
            || measurement.timeline_rev != request.timeline_rev
            || measurement.playback_at_ns.abs_diff(local_now_ns) > 1_000_000_000
            || self
                .last_drift_reply_at
                .is_some_and(|last| local_now_ns.saturating_sub(last) < 10_000_000_000)
        {
            return None;
        }
        self.last_drift_reply_at = Some(local_now_ns);
        Some(self.envelope(ClientMessage::ReportDrift(ReportDrift {
            seq: request.seq,
            local_pos_ms: measurement.rendered,
            expected_pos_ms: measurement.expected,
        })))
    }

    /// Produces the next due clock probe, after Welcome.
    pub fn poll_probe(&mut self, local_now_ns: u64) -> Option<ClientEnvelope> {
        self.snapshot.as_ref()?;
        let probe = self.probes.poll_probe(local_now_ns)?;
        Some(self.envelope(ClientMessage::Probe(probe)))
    }

    pub(crate) fn receive_probe_reply(
        &mut self,
        epoch: Epoch,
        reply: &ProbeReply,
        local_now_ns: u64,
    ) -> Result<bool, SessionError> {
        if epoch < self.highest_epoch
            || self.snapshot.is_none()
            || self
                .probes
                .receive_reply(reply, local_now_ns)
                .map_err(SessionError::Probe)?
                .is_none()
        {
            return Ok(false);
        }
        self.diagnostics.skew_limited |= self.probes.skew_limited();
        self.observe_epoch(epoch);
        Ok(true)
    }

    /// Earliest clock probe or playback transition in local monotonic nanoseconds.
    /// Recheck after handling incoming frames and keep a separate liveness timer.
    #[must_use]
    pub fn next_poll_at(&self) -> Option<u64> {
        self.snapshot
            .as_ref()
            .and_then(|_| self.probes.next_probe_at())
            .into_iter()
            .chain(self.next_playback_at())
            .min()
    }

    /// Maps local monotonic nanoseconds to room time once a clock probe succeeds.
    #[must_use]
    pub fn room_time(&self, local_ns: u64) -> Option<HostTime> {
        Some(self.probes.estimate()?.local_to_room(local_ns))
    }

    pub(crate) fn current(&self) -> bool {
        self.snapshot.is_some()
            && self.resync == ResyncState::Current
            && !self.awaiting_head_timeline
            && self.restart_not_before_ns.is_none()
    }

    /// Returns the playhead using the active timeline and current clock estimate.
    ///
    /// There is no playhead before Welcome, before clock estimation, without a
    /// current track, or before an initial future timeline takes effect.
    pub fn position(&mut self, local_now_ns: u64) -> Option<PosMs> {
        let estimate = self.probes.estimate()?;
        self.advance_playback(local_now_ns, &estimate);
        let timeline = self.playback.as_ref()?.current();
        Some(position_at(timeline, estimate.local_to_room(local_now_ns)))
    }

    /// Captures the known playback schedule for device presentation times.
    /// Returns `None` until the room clock and the current track's timeline are known.
    #[must_use]
    pub fn playback_schedule(&self) -> Option<PlaybackSchedule> {
        let estimate = self.probes.estimate()?;
        if let Some(playback) = &self.playback {
            return Some(playback.schedule_for_media(estimate));
        }
        let snapshot = self.playable_snapshot()?;
        Some(PlaybackSchedule::starting(
            snapshot.timeline,
            snapshot.state,
            estimate,
        ))
    }

    /// Returns playback state at the current local clock reading.
    ///
    /// Unlike the announced snapshot, this stays suspended until a scheduled
    /// group resume actually takes effect. Pass it to local drift correction.
    pub fn playback_state(&mut self, local_now_ns: u64) -> Option<PlaybackState> {
        self.activate_playback(local_now_ns);
        self.playback.as_ref().map(PlaybackTimeline::state)
    }

    /// Returns the group's target once suspension has reached its local deadline.
    pub fn active_group_seek(&mut self, local_now_ns: u64) -> Option<GroupSeek> {
        self.activate_playback(local_now_ns);
        let (epoch, _) = self.version()?;
        let snapshot = self.snapshot.as_ref()?;
        let playback = self.playback.as_ref()?;
        if snapshot.state != PlaybackState::Suspending
            || playback.state() != PlaybackState::Suspending
            || playback.current().rev != snapshot.timeline.rev
        {
            return None;
        }
        Some(GroupSeek {
            target: snapshot.timeline.base_pos_ms,
            epoch,
            rev: snapshot.timeline.rev,
        })
    }

    /// Builds a readiness report for the group seek the media pipeline observed.
    ///
    /// Returns `None` while waiting for resync or once the seek no longer matches
    /// the active target. A report uses the latest applied revision for that seek.
    pub fn group_seek_readiness(
        &mut self,
        seek: GroupSeek,
        readiness: SetReady,
        local_now_ns: u64,
    ) -> Option<ClientEnvelope> {
        if self.resync != ResyncState::Current || self.active_group_seek(local_now_ns)? != seek {
            return None;
        }
        Some(self.envelope(ClientMessage::SetReady(readiness)))
    }

    /// Takes one resync request, keeping other requests suppressed until recovery.
    pub fn take_resync_request(&mut self) -> Option<ClientEnvelope> {
        if self.resync != ResyncState::Needed {
            return None;
        }
        self.resync = ResyncState::Requested;
        Some(self.envelope(ClientMessage::Extension(Extension {
            name: RESYNC_REQUEST_EXTENSION.into(),
            payload: Vec::new(),
        })))
    }

    fn require_resync(&mut self) {
        if self.snapshot.is_some() && self.resync == ResyncState::Current {
            self.resync = ResyncState::Needed;
        }
    }

    fn observe_epoch(&mut self, epoch: Epoch) {
        if epoch > self.highest_epoch {
            self.highest_epoch = epoch;
            self.require_resync();
        }
    }

    fn invalid<T>(&mut self, reason: &'static str) -> Result<T, SessionError> {
        self.require_resync();
        Err(SessionError::InvalidMessage(reason))
    }

    pub(crate) fn envelope(&self, body: ClientMessage) -> ClientEnvelope {
        let rev = self.last_applied.map_or(Rev(0), |(_, rev)| rev);
        Envelope::new(self.highest_epoch, rev, body)
    }

    fn accept_update(&mut self, epoch: Epoch, rev: Rev) -> bool {
        let Some((applied_epoch, applied_rev)) = self.version() else {
            return false;
        };
        if rev < applied_rev {
            return false;
        }
        if epoch > applied_epoch {
            self.observe_epoch(epoch);
            return false;
        }
        if rev.0 > applied_rev.0.saturating_add(1) {
            self.require_resync();
        }
        self.resync == ResyncState::Current
    }

    pub(crate) fn stale_revision(&self, rev: Rev) -> bool {
        self.last_applied
            .is_some_and(|(_, applied_rev)| rev < applied_rev)
    }

    fn replace_snapshot(
        &mut self,
        snapshot: Snapshot,
        epoch: Epoch,
        rev: Rev,
        local_now_ns: u64,
    ) -> Result<bool, SessionError> {
        if self.stale_revision(rev) {
            return Ok(false);
        }
        if snapshot.room != self.room
            || snapshot.profile != Profile::ControlOnly
            || snapshot.host_mode != HostMode::SingleHost
            || !snapshot
                .members
                .iter()
                .any(|member| member.client_id == self.client_id)
        {
            return self.invalid("snapshot does not match this room or membership");
        }
        if snapshot.timeline.rev > rev || snapshot.queue_rev > rev {
            return self.invalid("snapshot components exceed the envelope revision");
        }
        self.validate_rate(snapshot.timeline.rate)?;
        if snapshot.state == PlaybackState::Suspending && !snapshot.timeline.rate.is_stopped() {
            return self.invalid("suspended snapshot has a running timeline");
        }

        if let Some(estimate) = self.probes.estimate() {
            self.advance_playback(local_now_ns, &estimate);
        }
        if let Some(previous) = &self.snapshot {
            if head_identity(&previous.queue) != head_identity(&snapshot.queue) {
                self.playback = None;
            } else if (previous.timeline != snapshot.timeline || previous.state != snapshot.state)
                && let Some(playback) = &mut self.playback
            {
                playback.schedule_state(snapshot.timeline, snapshot.state);
            }
        }
        self.snapshot = Some(snapshot);
        self.awaiting_head_timeline = false;
        self.highest_epoch = epoch;
        self.last_applied = Some((epoch, rev));
        self.resync = ResyncState::Current;
        Ok(true)
    }

    fn validate_rate(&mut self, rate: Rate) -> Result<(), SessionError> {
        if !rate.is_valid_playback() {
            self.diagnostics.rate_rejected = true;
            return self.invalid("timeline rate is outside the supported playback range");
        }
        Ok(())
    }

    fn apply_timeline(&mut self, timeline: Timeline, local_now_ns: u64) -> bool {
        if self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.timeline.rev >= timeline.rev)
        {
            return false;
        }
        if let Some(estimate) = self.probes.estimate() {
            self.advance_playback(local_now_ns, &estimate);
        }
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.timeline = timeline;
            snapshot.state = state_from_rate(timeline);
            self.awaiting_head_timeline = false;
        }
        if let Some(playback) = &mut self.playback {
            playback.schedule(timeline);
        }
        true
    }

    fn next_playback_at(&self) -> Option<u64> {
        let estimate = self.probes.estimate()?;
        if let Some(playback) = &self.playback {
            return playback.next_transition_at(&estimate);
        }
        let snapshot = self.playable_snapshot()?;
        Some(estimate.room_to_local(snapshot.timeline.base_host_time))
    }

    pub(crate) fn activate_playback(&mut self, local_now_ns: u64) -> bool {
        self.probes
            .estimate()
            .is_some_and(|estimate| self.advance_playback(local_now_ns, &estimate))
    }

    fn advance_playback(&mut self, local_now_ns: u64, estimate: &Estimate) -> bool {
        if let Some(playback) = &mut self.playback {
            return playback.activate_due(local_now_ns, estimate);
        }
        if let Some(snapshot) = self.playable_snapshot()
            && estimate.room_to_local(snapshot.timeline.base_host_time) <= local_now_ns
        {
            self.playback = Some(PlaybackTimeline::with_state(
                snapshot.timeline,
                snapshot.state,
            ));
            return true;
        }
        false
    }
}
