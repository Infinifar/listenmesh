//! Single-owner room state with a bounded mailbox and per-member output queues.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::time::Duration;

use lmp_core::clock::MonotonicClock;
use lmp_core::codec::{CodecError, MAX_MESSAGE_SIZE, encode, encode_shared};
use lmp_core::message::{
    ClientEnvelope, ClientId, ClientMessage, Content, DRIFT_CANARY_EXTENSION, Envelope, Hello,
    HostMode, Intent, Member, PROTOCOL_VERSION, PlayAction, PlaybackState, Probe, ProbeReply,
    Profile, QueueChanged, QueueEntry, RESYNC_REQUEST_EXTENSION, Resync, RoomId, ServerMessage,
    SetReady, Snapshot, Timeline, Welcome,
};
use lmp_core::time::{Epoch, HostTime, PosMs, Rate, Rev};
use lmp_core::timeline::position_at;
use lmp_quic::{MembershipProof, MembershipSecret};

use crate::drift::DriftCanary;

const MAX_QUEUE_ENTRIES: usize = 128;
const BEST_EFFORT_LEAD_NS: u64 = 50_000_000;
const NANOS_PER_SECOND: u64 = 1_000_000_000;
const MAX_PROBE_HZ: u8 = 10;

/// Limits for the room mailbox, output queues and membership.
#[derive(Clone, Copy, Debug)]
pub struct RoomConfig {
    /// Number of queued inputs before senders observe backpressure. Minimum one.
    pub inbox_capacity: usize,
    /// Number of queued outputs per member. Minimum one.
    pub outbox_capacity: usize,
    /// Maximum simultaneous members. Zero rejects all joins.
    pub max_members: usize,
    /// Maximum time to wait for buffers once a group seek takes effect.
    pub seek_timeout: Duration,
    /// Optional admission token for a new room membership.
    pub join_token: Option<MembershipSecret>,
}

impl Default for RoomConfig {
    fn default() -> Self {
        Self {
            inbox_capacity: 1_024,
            outbox_capacity: 16,
            max_members: 200,
            seek_timeout: Duration::from_secs(5),
            join_token: None,
        }
    }
}

/// Work submitted by the room's transport driver.
#[derive(Debug)]
pub enum RoomInput {
    /// One decoded client envelope.
    Message {
        /// Identity attached to this connection by the driver.
        from: ClientId,
        /// The received protocol envelope.
        envelope: ClientEnvelope,
        /// The receive time on the server's monotonic room clock.
        now: HostTime,
    },
    /// A connection left the room.
    Disconnected {
        /// Member whose connection ended.
        client_id: ClientId,
    },
    /// Advance scheduled room transitions even when no messages arrive.
    Tick {
        /// Current monotonic room time.
        now: HostTime,
    },
}

/// Reasons a room input could not be processed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RoomError {
    /// The wire version or the client's advertised capabilities are unsupported.
    #[error("unsupported protocol version or room capabilities")]
    UnsupportedPeer,
    /// The identity claimed by Hello does not match the connection.
    #[error("hello identity does not match the connection")]
    IdentityMismatch,
    /// Room membership cannot be used before a successful Hello.
    #[error("connection has not joined this room")]
    NotJoined,
    /// There is already a live member with this identity.
    #[error("member is already joined")]
    AlreadyJoined,
    /// The room's required admission token did not match.
    #[error("room admission token was missing or invalid")]
    AdmissionDenied,
    /// The resume proof refers to a membership that has already ended.
    #[error("room membership has expired")]
    ResumeExpired,
    /// No more members can be admitted.
    #[error("room membership limit reached")]
    RoomFull,
    /// The room ID and configured membership budget cannot fit on the wire.
    #[error("room metadata exceeds the snapshot size limit")]
    SnapshotTooLarge,
    /// A session counter has reached its largest wire value.
    #[error("room epoch or revision is exhausted")]
    CounterExhausted,
    /// The room could not encode an output envelope.
    #[error("could not encode a room envelope: {0}")]
    Encoding(#[from] CodecError),
}

#[derive(Debug)]
struct Connection {
    member: Member,
    outbox: VecDeque<Arc<[u8]>>,
    welcome_pending: bool,
    probe_interval_ns: Option<u64>,
    last_probe_at: Option<HostTime>,
    drift_canary: bool,
    resume_secret: Option<MembershipSecret>,
}

#[derive(Debug)]
pub(crate) struct Admission {
    pub(crate) proof: MembershipProof,
    pub(crate) initial_secret: MembershipSecret,
}

#[derive(Clone, Copy, Debug)]
enum SeekPhase {
    Buffering {
        deadline: HostTime,
        resume_rate: Rate,
    },
    Resuming,
}

/// Owns one room's version, queue, timeline and member connections.
///
/// The caller drives this actor, polls its outboxes, and supplies nondecreasing
/// room-clock timestamps. Each room has its own bounded inbox.
#[derive(Debug)]
pub struct Room {
    id: RoomId,
    config: RoomConfig,
    inbox: Receiver<RoomInput>,
    epoch: Epoch,
    rev: Rev,
    host: Option<ClientId>,
    members: BTreeMap<ClientId, Connection>,
    queue: Vec<QueueEntry>,
    queue_rev: Rev,
    queue_frame_budget: Option<usize>,
    active: Timeline,
    pending: Option<Timeline>,
    seek: Option<SeekPhase>,
    drift: DriftCanary,
}

impl Room {
    /// Creates an empty room and returns its bounded mailbox sender and owner.
    #[must_use]
    pub fn new(id: RoomId, mut config: RoomConfig) -> (SyncSender<RoomInput>, Self) {
        config.inbox_capacity = config.inbox_capacity.max(1);
        config.outbox_capacity = config.outbox_capacity.max(1);
        let (sender, inbox) = mpsc::sync_channel(config.inbox_capacity);
        let queue_frame_budget = queue_frame_budget(&id, config.max_members);
        let room = Self {
            drift: DriftCanary::new(&id),
            id,
            config,
            inbox,
            epoch: Epoch(0),
            rev: Rev(0),
            host: None,
            members: BTreeMap::new(),
            queue: Vec::new(),
            queue_rev: Rev(0),
            queue_frame_budget,
            active: Timeline {
                base_host_time: HostTime(0),
                base_pos_ms: PosMs(0),
                rate: Rate::ZERO,
                rev: Rev(0),
            },
            pending: None,
            seek: None,
        };
        (sender, room)
    }

    /// Processes at most one input without waiting for another sender.
    ///
    /// Returns false when there is no input to process.
    ///
    /// # Errors
    ///
    /// Returns an error for a rejected handshake, a message from a connection
    /// that has not joined, an exhausted counter or an encoding failure.
    pub fn process_next(&mut self) -> Result<bool, RoomError> {
        match self.inbox.try_recv() {
            Ok(input) => self.handle(input)?,
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => return Ok(false),
        }
        Ok(true)
    }

    // The QUIC driver already has its own bounded asynchronous inbox.
    pub(crate) fn handle(&mut self, input: RoomInput) -> Result<(), RoomError> {
        match input {
            RoomInput::Message {
                from,
                envelope,
                now,
            } => self.message(from, envelope, now),
            RoomInput::Disconnected { client_id } => self.remove(client_id),
            RoomInput::Tick { now } => self.advance_time(now),
        }
    }

    pub(crate) fn admit_connection(
        &mut self,
        from: ClientId,
        envelope: ClientEnvelope,
        admission: Option<Admission>,
        now: HostTime,
    ) -> Result<(), RoomError> {
        let ClientMessage::Hello(hello) = envelope.body else {
            return Err(RoomError::UnsupportedPeer);
        };
        if envelope.ver != PROTOCOL_VERSION {
            return Err(RoomError::UnsupportedPeer);
        }
        self.advance_time(now)?;
        self.join(from, hello, admission)
    }

    /// Pops the next encoded message for this member.
    ///
    /// Draining the first frame gives the driver's reliable ordered channel
    /// responsibility for delivering Welcome before subsequent messages.
    pub fn pop_for(&mut self, client_id: ClientId) -> Option<Arc<[u8]>> {
        let connection = self.members.get_mut(&client_id)?;
        let frame = connection.outbox.pop_front()?;
        connection.welcome_pending = false;
        Some(frame)
    }

    /// Builds the authoritative snapshot used for Welcome and Resync.
    ///
    /// If a scheduled update is pending, the snapshot carries its timeline.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let timeline = self.latest_timeline();
        Snapshot {
            room: self.id.clone(),
            profile: Profile::ControlOnly,
            host_mode: HostMode::SingleHost,
            host: self.host,
            state: match self.seek {
                Some(SeekPhase::Buffering { .. }) => PlaybackState::Suspending,
                _ if timeline.rate.is_stopped() => PlaybackState::Paused,
                _ => PlaybackState::Playing,
            },
            timeline,
            queue: self.queue.clone(),
            queue_rev: self.queue_rev,
            members: self
                .members
                .values()
                .map(|connection| connection.member.clone())
                .collect(),
        }
    }

    fn latest_timeline(&self) -> Timeline {
        self.pending.unwrap_or(self.active)
    }

    pub(crate) fn next_tick_at(&self) -> Option<HostTime> {
        self.pending
            .map(|timeline| timeline.base_host_time)
            .into_iter()
            .chain(self.next_seek_check())
            .chain(self.drift.next_at())
            .min()
    }

    fn next_seek_check(&self) -> Option<HostTime> {
        let Some(SeekPhase::Buffering { deadline, .. }) = self.seek else {
            return None;
        };
        if self
            .members
            .values()
            .all(|connection| connection.member.ready)
        {
            Some(self.latest_timeline().base_host_time)
        } else {
            Some(deadline)
        }
    }

    fn advance_time(&mut self, now: HostTime) -> Result<(), RoomError> {
        self.advance_playback(now)?;
        self.poll_drift_canary(now)
    }

    fn advance_playback(&mut self, now: HostTime) -> Result<(), RoomError> {
        if let Some(timeline) = self
            .pending
            .take_if(|timeline| timeline.base_host_time <= now)
        {
            self.active = timeline;
            if matches!(self.seek, Some(SeekPhase::Resuming)) {
                self.seek = None;
            }
        }
        let Some(SeekPhase::Buffering { resume_rate, .. }) = self.seek else {
            return Ok(());
        };
        if self.next_seek_check().is_none_or(|deadline| deadline > now) {
            return Ok(());
        }

        let rev = self.next_rev()?;
        let resume = Timeline {
            base_host_time: HostTime(now.0.saturating_add(BEST_EFFORT_LEAD_NS)),
            base_pos_ms: self.active.base_pos_ms,
            rate: resume_rate,
            rev,
        };
        let frame = self.frame_at(rev, ServerMessage::Timeline(resume))?;
        self.schedule(resume, now);
        self.seek = self.pending.map(|_| SeekPhase::Resuming);
        self.publish(Some(frame))
    }

    fn poll_drift_canary(&mut self, now: HostTime) -> Result<(), RoomError> {
        let playing =
            !self.active.rate.is_stopped() && self.pending.is_none() && self.seek.is_none();
        if !self.drift.poll(playing && !self.members.is_empty(), now) {
            return Ok(());
        }
        let mut peers = self.members.iter().filter(|(_, member)| {
            member.drift_canary
                && !member.welcome_pending
                && member.outbox.len() < self.config.outbox_capacity
        });
        let count = peers.clone().count();
        if count == 0 {
            return Ok(());
        }
        let Ok(random) = getrandom::u32() else {
            return Ok(());
        };
        let Some((&client, _)) = peers.nth(random as usize % count) else {
            return Ok(());
        };
        let request = self.drift.request(client, self.active.rev, now);
        let frame = self.frame_at(self.rev, ServerMessage::Extension(request))?;
        if let Some(member) = self.members.get_mut(&client) {
            member.outbox.push_back(frame);
        }
        Ok(())
    }

    fn message(
        &mut self,
        from: ClientId,
        envelope: ClientEnvelope,
        now: HostTime,
    ) -> Result<(), RoomError> {
        if envelope.ver != PROTOCOL_VERSION {
            return Err(RoomError::UnsupportedPeer);
        }
        self.advance_time(now)?;
        if let ClientMessage::Hello(hello) = envelope.body {
            return self.join(from, hello, None);
        }
        if !self.members.contains_key(&from) {
            return Err(RoomError::NotJoined);
        }
        if let ClientMessage::Extension(ref extension) = envelope.body
            && extension.name == RESYNC_REQUEST_EXTENSION
            && extension.payload.is_empty()
        {
            // A recovery request does not mutate room state and may carry the
            // old epoch if the frame announcing the new one was lost.
            return self.send_snapshot_to(from);
        }
        if envelope.epoch != self.epoch {
            return Ok(());
        }
        match envelope.body {
            ClientMessage::Probe(probe) => self.probe(from, probe, envelope.rev, now),
            ClientMessage::SetReady(ready) => self.set_ready(from, ready, envelope.rev, now),
            ClientMessage::Suggest(suggestion) => self.suggest(from, suggestion.track),
            ClientMessage::Intent(intent) => self.intent(from, intent, now),
            ClientMessage::ReportDrift(report)
                if (self.active.rev..=self.rev).contains(&envelope.rev) =>
            {
                self.drift.receive(from, &self.active, now, report);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn join(
        &mut self,
        from: ClientId,
        hello: Hello,
        admission: Option<Admission>,
    ) -> Result<(), RoomError> {
        if from != hello.client_id {
            return Err(RoomError::IdentityMismatch);
        }
        if hello.caps.versions.min > PROTOCOL_VERSION
            || !hello.caps.profiles.contains(&Profile::ControlOnly)
            || !hello.caps.host_modes.contains(&HostMode::SingleHost)
        {
            return Err(RoomError::UnsupportedPeer);
        }
        let hz = hello.clock_req.max_probe_hz.min(MAX_PROBE_HZ);
        let probe_interval_ns = (hz > 0).then(|| NANOS_PER_SECOND.div_ceil(u64::from(hz)));
        let drift_canary = hello
            .caps
            .extensions
            .iter()
            .any(|name| name == DRIFT_CANARY_EXTENSION);
        if let Some(existing) = self.members.get(&from) {
            let offered = admission
                .as_ref()
                .and_then(|admission| admission.proof.resume);
            if !existing
                .resume_secret
                .zip(offered)
                .is_some_and(|(current, offered)| current.matches(&offered))
            {
                return Err(RoomError::AlreadyJoined);
            }
            let welcome = self.snapshot_frame(true)?;
            if let Some(existing) = self.members.get_mut(&from) {
                existing.outbox.clear();
                existing.outbox.push_back(welcome);
                existing.welcome_pending = true;
                existing.probe_interval_ns = probe_interval_ns;
                existing.drift_canary = drift_canary;
            }
            return Ok(());
        }
        if let Some(required) = self.config.join_token
            && !admission
                .as_ref()
                .and_then(|admission| admission.proof.join)
                .is_some_and(|offered| required.matches(&offered))
        {
            return Err(RoomError::AdmissionDenied);
        }
        if admission
            .as_ref()
            .is_some_and(|admission| admission.proof.resume.is_some())
        {
            return Err(RoomError::ResumeExpired);
        }
        if self.members.len() >= self.config.max_members {
            return Err(RoomError::RoomFull);
        }
        if self.queue_frame_budget.is_none() {
            return Err(RoomError::SnapshotTooLarge);
        }
        let rev = self.next_rev()?;
        if self.members.is_empty() {
            self.host = Some(from);
        }
        self.members.insert(
            from,
            Connection {
                member: Member {
                    client_id: from,
                    ready: false,
                    buffered_until: None,
                },
                outbox: VecDeque::new(),
                welcome_pending: true,
                probe_interval_ns,
                last_probe_at: None,
                drift_canary,
                resume_secret: admission.map(|admission| admission.initial_secret),
            },
        );
        self.rev = rev;
        self.publish(None)
    }

    fn remove(&mut self, client_id: ClientId) -> Result<(), RoomError> {
        if !self.members.contains_key(&client_id) {
            return Ok(());
        }
        let rev = self.next_rev()?;
        let host_left = self.host == Some(client_id);
        if host_left {
            let epoch = self
                .epoch
                .0
                .checked_add(1)
                .ok_or(RoomError::CounterExhausted)?;
            self.host = None;
            self.epoch = Epoch(epoch);
        }
        self.members.remove(&client_id);
        self.drift.member_left(client_id, host_left);
        self.rev = rev;
        self.publish(None)
    }

    fn set_ready(
        &mut self,
        from: ClientId,
        mut report: SetReady,
        observed_rev: Rev,
        now: HostTime,
    ) -> Result<(), RoomError> {
        if matches!(self.seek, Some(SeekPhase::Buffering { .. })) {
            let seek = self.latest_timeline();
            if observed_rev < seek.rev || observed_rev > self.rev {
                return Ok(());
            }
            if report
                .buffered_until
                .is_some_and(|until| until < seek.base_pos_ms)
            {
                report.ready = false;
            }
        }
        let connection = self.members.get_mut(&from).ok_or(RoomError::NotJoined)?;
        if connection.member.ready == report.ready
            && connection.member.buffered_until == report.buffered_until
        {
            return Ok(());
        }
        let rev = increment_rev(self.rev)?;
        connection.member.ready = report.ready;
        connection.member.buffered_until = report.buffered_until;
        self.rev = rev;
        self.publish(None)?;
        self.advance_time(now)
    }

    fn suggest(&mut self, from: ClientId, content: Content) -> Result<(), RoomError> {
        let Some(budget) = self.queue_frame_budget else {
            return Ok(());
        };
        if self.queue.len() >= MAX_QUEUE_ENTRIES {
            return Ok(());
        }
        let rev = self.next_rev()?;
        self.queue.push(QueueEntry {
            entry_id: rev.0,
            content,
            added_by: Some(from),
        });
        let frame = match self.frame_at(
            rev,
            ServerMessage::QueueChanged(QueueChanged {
                tracks: self.queue.clone(),
                rev,
            }),
        ) {
            Ok(frame) if frame.len() <= budget => frame,
            Ok(_) | Err(CodecError::TooLarge { .. }) => {
                self.queue.pop();
                return Ok(());
            }
            Err(error) => {
                self.queue.pop();
                return Err(error.into());
            }
        };
        self.rev = rev;
        self.queue_rev = rev;
        self.publish(Some(frame))
    }

    fn intent(&mut self, from: ClientId, intent: Intent, now: HostTime) -> Result<(), RoomError> {
        if self.host != Some(from) || self.queue.is_empty() {
            return Ok(());
        }
        let effective_at = intent
            .at_host_time
            .filter(|at| *at >= now)
            .unwrap_or(HostTime(now.0.saturating_add(BEST_EFFORT_LEAD_NS)));
        let rate = match intent.action {
            PlayAction::Seek { pos_ms } => return self.begin_seek(pos_ms, effective_at, now),
            PlayAction::Play if self.seek.is_none() => Rate::NORMAL,
            PlayAction::Pause if self.seek.is_none() => Rate::ZERO,
            _ => return Ok(()),
        };
        let rev = self.next_rev()?;
        let timeline = Timeline {
            base_host_time: effective_at,
            // An update replaces any earlier pending transition, so only the
            // active timeline determines the replacement's starting position.
            base_pos_ms: position_at(&self.active, effective_at),
            rate,
            rev,
        };
        let frame = self.frame_at(rev, ServerMessage::Timeline(timeline))?;
        self.schedule(timeline, now);
        self.publish(Some(frame))
    }

    fn begin_seek(
        &mut self,
        target: PosMs,
        effective_at: HostTime,
        now: HostTime,
    ) -> Result<(), RoomError> {
        let resume_rate = match self.seek {
            Some(SeekPhase::Buffering { resume_rate, .. }) => resume_rate,
            Some(SeekPhase::Resuming) => self.latest_timeline().rate,
            None => self.active.rate,
        };
        let timeout_ns = u64::try_from(self.config.seek_timeout.as_nanos()).unwrap_or(u64::MAX);
        let rev = self.next_rev()?;
        self.schedule(
            Timeline {
                base_host_time: effective_at,
                base_pos_ms: target,
                rate: Rate::ZERO,
                rev,
            },
            now,
        );
        self.seek = Some(SeekPhase::Buffering {
            deadline: HostTime(effective_at.0.saturating_add(timeout_ns)),
            resume_rate,
        });
        for connection in self.members.values_mut() {
            connection.member.ready = false;
            connection.member.buffered_until = None;
        }
        self.publish(None)
    }

    fn schedule(&mut self, timeline: Timeline, now: HostTime) {
        if timeline.base_host_time <= now {
            self.active = timeline;
            self.pending = None;
        } else {
            self.pending = Some(timeline);
        }
        self.rev = timeline.rev;
    }

    fn probe(
        &mut self,
        from: ClientId,
        probe: Probe,
        rev: Rev,
        now: HostTime,
    ) -> Result<(), RoomError> {
        let connection = self.members.get(&from).ok_or(RoomError::NotJoined)?;
        if connection.outbox.len() >= self.config.outbox_capacity {
            return Ok(());
        }
        let request = Envelope::new(self.epoch, rev, ClientMessage::Probe(probe));
        let request_len = encode(&request)?.len();
        if let Some(frame) = self.build_probe_reply(from, probe, request_len, now, || now)?
            && let Some(connection) = self.members.get_mut(&from)
        {
            connection.outbox.push_back(Arc::from(frame));
        }
        Ok(())
    }

    pub(crate) fn datagram_probe_reply(
        &mut self,
        from: ClientId,
        envelope: ClientEnvelope,
        request_len: usize,
        received_at: HostTime,
        clock: &MonotonicClock,
    ) -> Result<Option<Vec<u8>>, RoomError> {
        let ClientMessage::Probe(probe) = envelope.body else {
            return Ok(None);
        };
        if envelope.ver != PROTOCOL_VERSION || envelope.epoch != self.epoch {
            return Ok(None);
        }
        self.build_probe_reply(from, probe, request_len, received_at, || {
            HostTime(clock.now_ns())
        })
    }

    fn build_probe_reply(
        &mut self,
        from: ClientId,
        probe: Probe,
        request_len: usize,
        received_at: HostTime,
        send_time: impl FnOnce() -> HostTime,
    ) -> Result<Option<Vec<u8>>, RoomError> {
        let connection = self.members.get_mut(&from).ok_or(RoomError::NotJoined)?;
        let Some(interval) = connection.probe_interval_ns else {
            return Ok(None);
        };
        if connection.welcome_pending
            || connection
                .last_probe_at
                .is_some_and(|last| received_at.0.saturating_sub(last.0) < interval)
        {
            return Ok(None);
        }
        let reply = Envelope::new(
            self.epoch,
            self.rev,
            ServerMessage::ProbeReply(ProbeReply {
                seq: probe.seq,
                t0: probe.t0,
                t1: received_at,
                t2: send_time(),
            }),
        );
        let frame = encode(&reply)?;
        if frame.len() <= request_len + 16 {
            connection.last_probe_at = Some(received_at);
            return Ok(Some(frame));
        }
        Ok(None)
    }

    fn next_rev(&self) -> Result<Rev, RoomError> {
        increment_rev(self.rev)
    }

    fn frame_at(&self, rev: Rev, message: ServerMessage) -> Result<Arc<[u8]>, CodecError> {
        encode_shared(&Envelope::new(self.epoch, rev, message))
    }

    fn snapshot_frame(&self, welcome: bool) -> Result<Arc<[u8]>, CodecError> {
        let snapshot = self.snapshot();
        let message = if welcome {
            ServerMessage::Welcome(Welcome {
                epoch: self.epoch,
                snapshot,
            })
        } else {
            ServerMessage::Resync(Resync { snapshot })
        };
        self.frame_at(self.rev, message)
    }

    fn send_snapshot_to(&mut self, client_id: ClientId) -> Result<(), RoomError> {
        let connection = self.members.get(&client_id).ok_or(RoomError::NotJoined)?;
        let frame = self.snapshot_frame(connection.welcome_pending)?;
        if let Some(connection) = self.members.get_mut(&client_id) {
            connection.outbox.clear();
            connection.outbox.push_back(frame);
        }
        Ok(())
    }

    fn publish(&mut self, update: Option<Arc<[u8]>>) -> Result<(), RoomError> {
        let has_welcomes = self.members.values().any(|member| member.welcome_pending);
        let needs_resync = self.members.values().any(|member| {
            !member.welcome_pending
                && (update.is_none() || member.outbox.len() >= self.config.outbox_capacity)
        });
        let welcome = has_welcomes
            .then(|| self.snapshot_frame(true))
            .transpose()?;
        let resync = needs_resync
            .then(|| self.snapshot_frame(false))
            .transpose()?;
        for connection in self.members.values_mut() {
            let replacement = if connection.welcome_pending {
                welcome.as_ref()
            } else if connection.outbox.len() >= self.config.outbox_capacity {
                resync.as_ref()
            } else {
                None
            };
            if let Some(frame) = replacement {
                connection.outbox.clear();
                connection.outbox.push_back(Arc::clone(frame));
            } else if let Some(frame) = update.as_ref().or(resync.as_ref()) {
                connection.outbox.push_back(Arc::clone(frame));
            }
        }
        Ok(())
    }
}

fn increment_rev(rev: Rev) -> Result<Rev, RoomError> {
    rev.0
        .checked_add(1)
        .map(Rev)
        .ok_or(RoomError::CounterExhausted)
}

fn queue_frame_budget(id: &RoomId, max_members: usize) -> Option<usize> {
    // Every member needs at least 16 ID bytes. Reject impossible configured
    // caps up front, before allocating the synthetic worst-case list.
    if max_members > MAX_MESSAGE_SIZE / 16 || id.0.len() > MAX_MESSAGE_SIZE {
        return None;
    }
    let epoch = Epoch(u64::MAX);
    let rev = Rev(u64::MAX);
    let client_id = ClientId([0; 16]);
    let frame = Envelope::new(
        epoch,
        rev,
        ServerMessage::Welcome(Welcome {
            epoch,
            snapshot: Snapshot {
                room: id.clone(),
                profile: Profile::ControlOnly,
                host_mode: HostMode::SingleHost,
                host: Some(client_id),
                state: PlaybackState::Playing,
                timeline: Timeline {
                    base_host_time: HostTime(u64::MAX),
                    base_pos_ms: PosMs(u64::MAX),
                    rate: Rate(u32::MAX),
                    rev,
                },
                queue: Vec::new(),
                queue_rev: rev,
                members: vec![
                    Member {
                        client_id,
                        ready: true,
                        buffered_until: Some(PosMs(u64::MAX)),
                    };
                    max_members
                ],
            },
        }),
    );
    let overhead = encode(&frame).ok()?.len();
    // The whole QueueChanged frame is larger than its queue sequence alone,
    // including any growth in the sequence length prefix. Reserving both
    // frames together leaves room for future joins and timeline changes.
    MAX_MESSAGE_SIZE.checked_sub(overhead)
}
