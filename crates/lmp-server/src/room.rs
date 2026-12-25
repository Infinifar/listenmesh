//! Single-owner room state with a bounded mailbox and per-member output queues.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::time::Duration;

use lmp_core::codec::{CodecError, MAX_MESSAGE_SIZE, encode, encode_shared};
use lmp_core::message::{
    ClientEnvelope, ClientId, ClientMessage, Content, DRIFT_CANARY_EXTENSION, Envelope, Extension,
    HOST_RECLAIM_EXTENSION, Hello, HostChangeReason, HostChanged, HostMode, Intent,
    MEMBER_JOINED_EXTENSION, MEMBER_LEFT_EXTENSION, Member, PROTOCOL_VERSION, PlayAction,
    PlaybackState, Probe, ProbeReply, Profile, QueueChanged, QueueEntry, RESYNC_REQUEST_EXTENSION,
    Resync, RoomId, ServerMessage, ServerRestarting, SetReady, Snapshot, Timeline, Welcome,
};
use lmp_core::time::{Epoch, HostTime, PosMs, Rate, Rev};
use lmp_core::timeline::position_at;
use lmp_quic::{MembershipProof, MembershipSecret};

use crate::drift::DriftCanary;
use crate::limits::{AdmissionLimits, Budget, CONTROL_TRAFFIC, IDENTITY_ADMISSION};

pub(crate) mod checkpoint;

const MAX_QUEUE_ENTRIES: usize = 128;
const BEST_EFFORT_LEAD_NS: u64 = 50_000_000;
const NANOS_PER_SECOND: u64 = 1_000_000_000;
const MAX_PROBE_HZ: u8 = 10;
const HOST_SILENCE_NS: u64 = 30 * NANOS_PER_SECOND;
const HOST_RECLAIM_NS: u64 = 10 * 60 * NANOS_PER_SECOND;

pub(crate) struct ProbeResponse {
    epoch: Epoch,
    rev: Rev,
    probe: Probe,
    received_at: HostTime,
    byte_limit: usize,
}

impl ProbeResponse {
    pub(crate) fn encode(self, sent_at: HostTime) -> Result<Option<Vec<u8>>, CodecError> {
        let reply = Envelope::new(
            self.epoch,
            self.rev,
            ServerMessage::ProbeReply(ProbeReply {
                seq: self.probe.seq,
                t0: self.probe.t0,
                t1: self.received_at,
                t2: sent_at,
            }),
        );
        let frame = encode(&reply)?;
        Ok((frame.len() <= self.byte_limit).then_some(frame))
    }
}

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
    /// Minimum membership age for election as deputy.
    pub deputy_min_tenure: Duration,
}

impl Default for RoomConfig {
    fn default() -> Self {
        Self {
            inbox_capacity: 1_024,
            outbox_capacity: 16,
            max_members: 200,
            seek_timeout: Duration::from_secs(5),
            join_token: None,
            deputy_min_tenure: Duration::from_secs(2),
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
    /// A member explicitly left the room.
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
    /// The admission attempt exceeded its source or identity budget.
    #[error("room admission rate limit reached")]
    AdmissionRateLimited,
    /// The member exceeded its reliable control budget.
    #[error("room control rate limit reached")]
    ControlRateLimited,
    /// No more members can be admitted.
    #[error("room membership limit reached")]
    RoomFull,
    /// The room ID and configured membership budget cannot fit on the wire.
    #[error("room metadata exceeds the snapshot size limit")]
    SnapshotTooLarge,
    /// The saved room cannot be restored with these settings.
    #[error("could not restore room checkpoint: {0}")]
    InvalidCheckpoint(&'static str),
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
    joined_at: HostTime,
    control_budget: Budget,
    outbox: VecDeque<Arc<[u8]>>,
    online: bool,
    welcome_pending: bool,
    pending_host_change: Option<Arc<[u8]>>,
    probe_interval_ns: Option<u64>,
    last_probe_at: Option<HostTime>,
    drift_canary: bool,
    supports_member_joined: bool,
    supports_member_left: bool,
    resume_secret: Option<MembershipSecret>,
    resumed_in: Option<Epoch>,
    rtt: Option<Duration>,
}

impl Connection {
    fn new(
        client_id: ClientId,
        resume_secret: Option<MembershipSecret>,
        joined_at: HostTime,
    ) -> Self {
        Self {
            member: Member {
                client_id,
                ready: false,
                buffered_until: None,
            },
            joined_at,
            control_budget: Budget::default(),
            outbox: VecDeque::new(),
            online: true,
            welcome_pending: true,
            pending_host_change: None,
            probe_interval_ns: None,
            last_probe_at: None,
            drift_canary: false,
            supports_member_joined: false,
            supports_member_left: false,
            resume_secret,
            resumed_in: None,
            rtt: None,
        }
    }

    fn replace_outbox(&mut self, snapshot: &Arc<[u8]>, capacity: usize) {
        self.outbox.clear();
        self.outbox.extend(self.pending_host_change.iter().cloned());
        if self.outbox.len() < capacity {
            self.outbox.push_back(Arc::clone(snapshot));
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct HostAuthority {
    client_id: ClientId,
    silent_at: HostTime,
}

impl HostAuthority {
    fn new(client_id: ClientId, now: HostTime) -> Self {
        Self {
            client_id,
            silent_at: HostTime(now.0.saturating_add(HOST_SILENCE_NS)),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ReclaimGrant {
    secret: MembershipSecret,
    expires_at: HostTime,
    epoch: Epoch,
}

#[derive(Debug)]
pub(crate) struct Admission {
    pub(crate) proof: MembershipProof,
    pub(crate) initial_secret: MembershipSecret,
}

#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize)]
enum SeekPhase {
    Buffering {
        deadline: HostTime,
        resume_rate: Rate,
    },
    Resuming,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct PendingSkip {
    at: HostTime,
    media_rev: Rev,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PlaybackOptions {
    pub(crate) nominal_rate: Rate,
    pub(crate) skip: Option<PendingSkip>,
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
    now: HostTime,
    host: Option<HostAuthority>,
    waiting_for_deputy: Option<ClientId>,
    reclaim_grants: BTreeMap<ClientId, ReclaimGrant>,
    members: BTreeMap<ClientId, Connection>,
    identity_admissions: AdmissionLimits<ClientId>,
    restored_members_until: Option<HostTime>,
    queue: Vec<QueueEntry>,
    queue_rev: Rev,
    readiness_rev: Rev,
    queue_frame_budget: Option<usize>,
    active: Timeline,
    pending: Option<Timeline>,
    playback: PlaybackOptions,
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
            now: HostTime(0),
            host: None,
            waiting_for_deputy: None,
            reclaim_grants: BTreeMap::new(),
            members: BTreeMap::new(),
            identity_admissions: AdmissionLimits::new(IDENTITY_ADMISSION),
            restored_members_until: None,
            queue: Vec::new(),
            queue_rev: Rev(0),
            readiness_rev: Rev(0),
            queue_frame_budget,
            active: Timeline {
                base_host_time: HostTime(0),
                base_pos_ms: PosMs(0),
                rate: Rate::ZERO,
                rev: Rev(0),
            },
            pending: None,
            playback: PlaybackOptions::default(),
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
            } => self.message(from, envelope, now, now),
            RoomInput::Disconnected { client_id } => {
                self.transport_closed(client_id, self.now, true)
            }
            RoomInput::Tick { now } => self.advance_time(now),
        }
    }

    pub(crate) fn admit_connection(
        &mut self,
        from: ClientId,
        envelope: ClientEnvelope,
        admission: Option<Admission>,
        now: HostTime,
    ) -> Result<Budget, RoomError> {
        let ClientMessage::Hello(hello) = envelope.body else {
            return Err(RoomError::UnsupportedPeer);
        };
        if envelope.ver != PROTOCOL_VERSION {
            return Err(RoomError::UnsupportedPeer);
        }
        self.advance_time(now)?;
        self.join(from, hello, admission)?;
        self.members
            .get(&from)
            .map(|member| member.control_budget)
            .ok_or(RoomError::NotJoined)
    }

    /// Pops the next encoded message for this member.
    ///
    /// Draining the first frame gives the driver's reliable ordered channel
    /// responsibility for delivering Welcome before subsequent messages.
    pub fn pop_for(&mut self, client_id: ClientId) -> Option<Arc<[u8]>> {
        let connection = self.members.get_mut(&client_id)?;
        let frame = connection.outbox.pop_front()?;
        connection.welcome_pending = false;
        let sent_host_change = connection
            .pending_host_change
            .as_ref()
            .is_some_and(|change| Arc::ptr_eq(change, &frame));
        if sent_host_change {
            connection.pending_host_change = None;
        }
        if sent_host_change
            && self.config.outbox_capacity == 1
            && let Ok(snapshot) = self.snapshot_frame(false)
            && let Some(connection) = self.members.get_mut(&client_id)
        {
            connection.outbox.push_back(snapshot);
        }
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
            host: self.host.map(|host| host.client_id),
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

    pub(crate) fn has_members(&self) -> bool {
        !self.members.is_empty()
    }

    fn skip_at(&self) -> Option<HostTime> {
        self.playback
            .skip
            .filter(|skip| skip.media_rev == self.readiness_rev)
            .map(|skip| skip.at)
    }

    pub(crate) fn next_tick_at(&self) -> Option<HostTime> {
        self.pending
            .map(|timeline| timeline.base_host_time)
            .into_iter()
            .chain(self.skip_at())
            .chain(self.next_seek_check())
            .chain(self.drift.next_at())
            .chain(self.next_election_at())
            .chain(self.restored_members_until)
            .min()
    }

    fn next_seek_check(&self) -> Option<HostTime> {
        let Some(SeekPhase::Buffering { deadline, .. }) = self.seek else {
            return None;
        };
        if self
            .members
            .values()
            .filter(|connection| connection.online || self.restored_members_until.is_some())
            .all(|connection| connection.member.ready)
        {
            Some(self.latest_timeline().base_host_time)
        } else {
            Some(deadline)
        }
    }

    fn advance_time(&mut self, now: HostTime) -> Result<(), RoomError> {
        self.now = self.now.max(now);
        if self
            .restored_members_until
            .is_some_and(|until| until <= now)
        {
            self.restored_members_until = None;
            let host = self.host.map(|host| host.client_id);
            if self
                .members
                .values()
                .any(|member| !member.online && Some(member.member.client_id) != host)
            {
                let rev = self.next_rev()?;
                self.members
                    .retain(|&id, member| member.online || Some(id) == host);
                self.rev = rev;
                self.publish(None)?;
            }
        }
        self.advance_playback(now)?;
        if let Some(host) = self.host.filter(|host| host.silent_at <= now) {
            self.failover(host.client_id, HostChangeReason::HostSilent, now)?;
        } else if let Some(previous) = self.waiting_for_deputy
            && let Some(deputy) = self.select_deputy(previous, now)
        {
            self.change_host(Some(deputy), HostChangeReason::ServerDecision, now)?;
        }
        self.poll_drift_canary(now)
    }

    fn advance_playback(&mut self, now: HostTime) -> Result<(), RoomError> {
        // A late tick must not apply an old track's transition after the skip.
        let skip = self.skip_at().filter(|at| *at <= now);
        if let Some(timeline) = self
            .pending
            .take_if(|timeline| timeline.base_host_time <= skip.unwrap_or(now))
        {
            self.activate(timeline);
            if matches!(self.seek, Some(SeekPhase::Resuming)) {
                self.seek = None;
            }
        }
        if let Some(at) = skip {
            return self.skip_next(at);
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
            member.online
                && member.drift_canary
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

    pub(crate) fn message(
        &mut self,
        from: ClientId,
        envelope: ClientEnvelope,
        received_at: HostTime,
        now: HostTime,
    ) -> Result<(), RoomError> {
        if envelope.ver != PROTOCOL_VERSION {
            return Err(RoomError::UnsupportedPeer);
        }
        if !matches!(
            envelope.body,
            ClientMessage::Hello(_) | ClientMessage::Probe(_)
        ) && let Some(connection) = self.members.get_mut(&from)
            && !connection.control_budget.take(CONTROL_TRAFFIC, received_at)
        {
            self.advance_time(now)?;
            return Err(RoomError::ControlRateLimited);
        }
        self.observe_host_activity(from, &envelope, received_at);
        self.advance_time(now)?;
        if let ClientMessage::Hello(hello) = envelope.body {
            return self.join(from, hello, None);
        }
        if !self.members.get(&from).is_some_and(|member| member.online) {
            return Err(RoomError::NotJoined);
        }
        if is_resync_request(&envelope.body) {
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
            ClientMessage::Intent(intent)
                if intent.action != PlayAction::SkipNext
                    || self.accepts_media_revision(envelope.rev) =>
            {
                self.intent(from, intent, now)
            }
            ClientMessage::Extension(extension)
                if extension.name == HOST_RECLAIM_EXTENSION && extension.payload.is_empty() =>
            {
                self.reclaim(from, now)
            }
            ClientMessage::ReportDrift(report)
                if (self.active.rev..=self.rev).contains(&envelope.rev) =>
            {
                self.drift.receive(from, &self.active, now, report);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn supports_hello(hello: &Hello) -> bool {
        (hello.caps.versions.min..=hello.caps.versions.max).contains(&PROTOCOL_VERSION)
            && hello.caps.profiles.contains(&Profile::ControlOnly)
            && hello.caps.host_modes.contains(&HostMode::SingleHost)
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
        if !Self::supports_hello(&hello) {
            return Err(RoomError::UnsupportedPeer);
        }
        let hz = hello.clock_req.max_probe_hz.min(MAX_PROBE_HZ);
        let probe_interval_ns = (hz > 0).then(|| NANOS_PER_SECOND.div_ceil(u64::from(hz)));
        let supports_extension =
            |extension: &str| hello.caps.extensions.iter().any(|name| name == extension);
        let drift_canary = supports_extension(DRIFT_CANARY_EXTENSION);
        let supports_member_joined = supports_extension(MEMBER_JOINED_EXTENSION);
        let supports_member_left = supports_extension(MEMBER_LEFT_EXTENSION);
        let proof = admission
            .as_ref()
            .map_or(MembershipProof::default(), |admission| admission.proof);
        let verified_resume = self.verified_resume(from, proof.resume, self.now);
        if self.members.contains_key(&from) {
            if verified_resume.is_none() {
                return Err(RoomError::AlreadyJoined);
            }
            if !self.identity_admissions.take(from, self.now) {
                return Err(RoomError::AdmissionRateLimited);
            }
            let welcome = self.snapshot_frame(true)?;
            if let Some(existing) = self.members.get_mut(&from) {
                existing.outbox.clear();
                existing.outbox.push_back(welcome);
                existing.online = true;
                existing.welcome_pending = true;
                existing.pending_host_change = None;
                existing.probe_interval_ns = probe_interval_ns;
                existing.last_probe_at = None;
                existing.drift_canary = drift_canary;
                existing.supports_member_joined = supports_member_joined;
                existing.supports_member_left = supports_member_left;
                existing.resumed_in = Some(self.epoch);
            }
            self.note_host_activity(from, self.now);
            return Ok(());
        }
        if verified_resume.is_none() {
            if self.reclaim_grant(from, self.now).is_some() {
                return Err(RoomError::AdmissionDenied);
            }
            if proof.resume.is_some() {
                return Err(RoomError::ResumeExpired);
            }
        }
        let resume_secret = verified_resume;
        if resume_secret.is_none()
            && let Some(required) = self.config.join_token
            && !proof.join.is_some_and(|offered| required.matches(&offered))
        {
            return Err(RoomError::AdmissionDenied);
        }
        if self.members.len() >= self.config.max_members {
            return Err(RoomError::RoomFull);
        }
        if self.queue_frame_budget.is_none() {
            return Err(RoomError::SnapshotTooLarge);
        }
        if !self.identity_admissions.take(from, self.now) {
            return Err(RoomError::AdmissionRateLimited);
        }
        let rev = self.next_rev()?;
        if self.members.is_empty() && resume_secret.is_none() {
            self.host = Some(HostAuthority::new(from, self.now));
            self.waiting_for_deputy = None;
        }
        self.members.insert(
            from,
            Connection {
                probe_interval_ns,
                drift_canary,
                supports_member_joined,
                supports_member_left,
                resumed_in: resume_secret.map(|_| self.epoch),
                ..Connection::new(
                    from,
                    resume_secret.or_else(|| admission.map(|admission| admission.initial_secret)),
                    self.now,
                )
            },
        );
        self.rev = rev;
        let joined = self.frame_at(
            rev,
            ServerMessage::Extension(Extension::member_joined(from)),
        )?;
        self.publish_with_fallback(Some(joined), |member| member.supports_member_joined)
    }

    pub(crate) fn transport_closed(
        &mut self,
        client_id: ClientId,
        now: HostTime,
        explicit: bool,
    ) -> Result<(), RoomError> {
        self.mark_offline(client_id);
        if explicit && self.is_host(client_id) {
            self.now = self.now.max(now);
            self.advance_playback(now)?;
            return self.failover(client_id, HostChangeReason::HostLeft, now);
        }
        self.advance_time(now)?;
        if self.is_host(client_id) || !self.members.contains_key(&client_id) {
            // Keep the membership available for authenticated reconnect during
            // the silence interval.
            return Ok(());
        }
        let rev = self.next_rev()?;
        self.members.remove(&client_id);
        self.drift.member_left(client_id, false);
        self.rev = rev;
        let left = self.frame_at(
            rev,
            ServerMessage::Extension(Extension::member_left(client_id)),
        )?;
        self.publish_with_fallback(Some(left), |member| member.supports_member_left)?;
        self.advance_playback(now)
    }

    pub(crate) fn update_rtt(&mut self, from: ClientId, rtt: Duration) {
        if let Some(connection) = self.members.get_mut(&from) {
            connection.rtt = Some(rtt);
        }
    }

    pub(crate) fn mark_offline(&mut self, from: ClientId) {
        if let Some(connection) = self.members.get_mut(&from) {
            connection.online = false;
            connection.outbox.clear();
            connection.pending_host_change = None;
        }
    }

    pub(crate) fn is_host(&self, from: ClientId) -> bool {
        self.host.is_some_and(|host| host.client_id == from)
    }

    pub(crate) fn next_election_at(&self) -> Option<HostTime> {
        self.host
            .map(|host| host.silent_at)
            .or_else(|| self.next_deputy_at())
    }

    fn observe_host_activity(
        &mut self,
        from: ClientId,
        envelope: &ClientEnvelope,
        received_at: HostTime,
    ) {
        if !self.is_host(from)
            || envelope.ver != PROTOCOL_VERSION
            || matches!(envelope.body, ClientMessage::Hello(_))
            || (envelope.epoch != self.epoch && !is_resync_request(&envelope.body))
        {
            return;
        }
        if self.members.get(&from).is_some_and(|member| {
            member.online
                && !member.welcome_pending
                && (!matches!(envelope.body, ClientMessage::Probe(_))
                    || member.probe_interval_ns.is_some())
        }) {
            self.note_host_activity(from, received_at);
        }
    }

    fn note_host_activity(&mut self, from: ClientId, now: HostTime) {
        if let Some(host) = &mut self.host
            && host.client_id == from
            && now < host.silent_at
        {
            host.silent_at = host.silent_at.max(HostAuthority::new(from, now).silent_at);
        }
    }

    fn failover(
        &mut self,
        previous: ClientId,
        reason: HostChangeReason,
        now: HostTime,
    ) -> Result<(), RoomError> {
        let new_host = self.select_deputy(previous, now);
        let defer = new_host.is_none() && self.deputy_candidates(previous, now).next().is_some();
        self.change_host(new_host, reason, now)?;
        self.waiting_for_deputy = defer.then_some(previous);
        Ok(())
    }

    fn deputy_eligible_at(&self, member: &Connection) -> HostTime {
        let min_tenure_ns =
            u64::try_from(self.config.deputy_min_tenure.as_nanos()).unwrap_or(u64::MAX);
        HostTime(member.joined_at.0.saturating_add(min_tenure_ns))
    }

    fn deputy_candidates(
        &self,
        previous: ClientId,
        now: HostTime,
    ) -> impl Iterator<Item = (&ClientId, &Connection)> {
        let playhead = position_at(&self.active, now);
        self.members.iter().filter(move |&(&id, connection)| {
            id != previous
                && connection.online
                && !connection.welcome_pending
                && connection.member.ready
                && connection
                    .member
                    .buffered_until
                    .is_none_or(|until| until >= playhead)
        })
    }

    fn select_deputy(&self, previous: ClientId, now: HostTime) -> Option<ClientId> {
        self.deputy_candidates(previous, now)
            .filter(|(_, member)| self.deputy_eligible_at(member) <= now)
            .min_by_key(|&(&id, connection)| (connection.rtt.unwrap_or(Duration::MAX), id))
            .map(|(&id, _)| id)
    }

    fn next_deputy_at(&self) -> Option<HostTime> {
        self.deputy_candidates(self.waiting_for_deputy?, self.now)
            .map(|(_, member)| self.deputy_eligible_at(member))
            .min()
    }

    fn reclaim_grant(&self, from: ClientId, now: HostTime) -> Option<ReclaimGrant> {
        self.reclaim_grants
            .get(&from)
            .copied()
            .filter(|grant| now < grant.expires_at)
    }

    pub(crate) fn verified_resume(
        &self,
        client: ClientId,
        offered: Option<MembershipSecret>,
        now: HostTime,
    ) -> Option<MembershipSecret> {
        let offered = offered?;
        let expected = match self.members.get(&client) {
            Some(member) => member.resume_secret,
            None => self.reclaim_grant(client, now).map(|grant| grant.secret),
        }?;
        expected.matches(&offered).then_some(offered)
    }

    fn reclaim(&mut self, from: ClientId, now: HostTime) -> Result<(), RoomError> {
        let Some(grant) = self.reclaim_grant(from, now) else {
            return Ok(());
        };
        let eligible = self.members.get(&from).is_some_and(|connection| {
            connection
                .resumed_in
                .is_some_and(|epoch| epoch >= grant.epoch)
                && connection
                    .resume_secret
                    .is_some_and(|secret| grant.secret.matches(&secret))
        });
        if !eligible {
            return Ok(());
        }
        self.change_host(Some(from), HostChangeReason::Reclaimed, now)
    }

    fn change_host(
        &mut self,
        new_host: Option<ClientId>,
        reason: HostChangeReason,
        now: HostTime,
    ) -> Result<(), RoomError> {
        let epoch = self
            .epoch
            .0
            .checked_add(1)
            .map(Epoch)
            .ok_or(RoomError::CounterExhausted)?;
        let rev = self.next_rev()?;
        let event = new_host
            .map(|new_host| {
                encode_shared(&Envelope::new(
                    epoch,
                    rev,
                    ServerMessage::HostChanged(HostChanged {
                        epoch,
                        new_host,
                        reason,
                    }),
                ))
            })
            .transpose()?;
        if let Some(previous) = self.host {
            let id = previous.client_id;
            if matches!(
                reason,
                HostChangeReason::HostLeft | HostChangeReason::HostSilent
            ) && let Some(secret) = self
                .members
                .get(&id)
                .and_then(|member| member.resume_secret)
            {
                self.reclaim_grants
                    .retain(|_, grant| grant.expires_at > now);
                if self.reclaim_grants.len() >= self.config.max_members
                    && !self.reclaim_grants.contains_key(&id)
                    && let Some((&oldest, _)) = self
                        .reclaim_grants
                        .iter()
                        .min_by_key(|(_, grant)| grant.epoch)
                {
                    self.reclaim_grants.remove(&oldest);
                }
                self.reclaim_grants.insert(
                    id,
                    ReclaimGrant {
                        secret,
                        expires_at: HostTime(now.0.saturating_add(HOST_RECLAIM_NS)),
                        epoch,
                    },
                );
            }
            if reason == HostChangeReason::HostLeft
                || self.members.get(&id).is_some_and(|member| !member.online)
            {
                self.members.remove(&id);
            }
            self.drift.member_left(id, true);
        }
        if let Some(id) = new_host {
            self.reclaim_grants.remove(&id);
        }
        self.host = new_host.map(|id| HostAuthority::new(id, now));
        self.waiting_for_deputy = None;
        self.epoch = epoch;
        self.rev = rev;
        match event {
            Some(frame) => self.publish_host_change(&frame),
            None => self.publish(None),
        }
    }

    fn accepts_media_revision(&self, observed_rev: Rev) -> bool {
        // A new head or group seek invalidates old readiness and end-of-stream
        // events. Appending to the queue changes queue_rev but not this floor.
        (self.readiness_rev..=self.rev).contains(&observed_rev)
    }

    fn set_ready(
        &mut self,
        from: ClientId,
        mut report: SetReady,
        observed_rev: Rev,
        now: HostTime,
    ) -> Result<(), RoomError> {
        if !self.accepts_media_revision(observed_rev) {
            return Ok(());
        }
        if matches!(self.seek, Some(SeekPhase::Buffering { .. }))
            && report
                .buffered_until
                .is_some_and(|until| until < self.latest_timeline().base_pos_ms)
        {
            report.ready = false;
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
        if self.queue.len() == 1 && self.reset_readiness(rev) {
            return self.publish(None);
        }
        self.publish(Some(frame))
    }

    fn intent(&mut self, from: ClientId, intent: Intent, now: HostTime) -> Result<(), RoomError> {
        if !self.is_host(from) || self.queue.is_empty() {
            return Ok(());
        }
        let effective_at = intent
            .at_host_time
            .filter(|at| *at >= now)
            .unwrap_or(HostTime(now.0.saturating_add(BEST_EFFORT_LEAD_NS)));
        let rate = match intent.action {
            PlayAction::Seek { pos_ms } => return self.begin_seek(pos_ms, effective_at, now),
            PlayAction::SkipNext => {
                if effective_at <= now {
                    return self.skip_next(effective_at);
                }
                // Queue changes take effect on receipt. Retain the current head
                // until the deadline, but checkpoint the timer at its own revision.
                self.rev = self.next_rev()?;
                self.playback.skip = Some(PendingSkip {
                    at: effective_at,
                    media_rev: self.readiness_rev,
                });
                return self.publish(None);
            }
            PlayAction::Play if self.seek.is_none() => self.playback.nominal_rate,
            PlayAction::Pause if self.seek.is_none() => Rate::ZERO,
            PlayAction::SetRate { rate }
                if self.seek.is_none()
                    && !self.active.rate.is_stopped()
                    && !rate.is_stopped()
                    && rate.is_valid_playback() =>
            {
                rate
            }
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

    fn resume_rate(&self) -> Rate {
        match self.seek {
            Some(SeekPhase::Buffering { resume_rate, .. }) => resume_rate,
            Some(SeekPhase::Resuming) => self.latest_timeline().rate,
            None => self.active.rate,
        }
    }

    fn skip_next(&mut self, effective_at: HostTime) -> Result<(), RoomError> {
        let rev = self.next_rev()?;
        let rate = if self.queue.len() > 1 {
            self.resume_rate()
        } else {
            Rate::ZERO
        };
        self.queue.remove(0);
        self.queue_rev = rev;
        self.playback.skip = None;
        self.seek = None;
        self.schedule(
            Timeline {
                base_host_time: effective_at,
                base_pos_ms: PosMs(0),
                rate,
                rev,
            },
            effective_at,
        );
        self.reset_readiness(rev);
        // Deliver queue, playhead and cleared buffers as one atomic change.
        self.publish(None)
    }

    fn begin_seek(
        &mut self,
        target: PosMs,
        effective_at: HostTime,
        now: HostTime,
    ) -> Result<(), RoomError> {
        let resume_rate = self.resume_rate();
        let timeout_ns = u64::try_from(self.config.seek_timeout.as_nanos()).unwrap_or(u64::MAX);
        let rev = self.next_rev()?;
        // Invalidate end-of-track requests already scheduled for the old
        // playhead, just as accepts_media_revision rejects late arrivals.
        self.playback.skip = None;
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
        self.reset_readiness(rev);
        self.publish(None)
    }

    fn reset_readiness(&mut self, rev: Rev) -> bool {
        self.readiness_rev = rev;
        let mut changed = false;
        for connection in self.members.values_mut() {
            changed |= connection.member.ready || connection.member.buffered_until.is_some();
            connection.member.ready = false;
            connection.member.buffered_until = None;
        }
        changed
    }

    fn activate(&mut self, timeline: Timeline) {
        if !timeline.rate.is_stopped() {
            self.playback.nominal_rate = timeline.rate;
        }
        self.active = timeline;
    }

    fn schedule(&mut self, timeline: Timeline, now: HostTime) {
        if timeline.base_host_time <= now {
            self.activate(timeline);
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
        if let Some(reply) = self.prepare_probe(from, probe, request_len + 16, now)
            && let Some(frame) = reply.encode(now)?
            && let Some(connection) = self.members.get_mut(&from)
        {
            connection.outbox.push_back(Arc::from(frame));
        }
        Ok(())
    }

    pub(crate) fn receive_probe(
        &mut self,
        from: ClientId,
        envelope: ClientEnvelope,
        request_len: usize,
        received_at: HostTime,
    ) -> Option<ProbeResponse> {
        self.observe_host_activity(from, &envelope, received_at);
        let ClientMessage::Probe(probe) = envelope.body else {
            return None;
        };
        if envelope.ver != PROTOCOL_VERSION || envelope.epoch != self.epoch {
            return None;
        }
        self.prepare_probe(from, probe, request_len, received_at)
    }

    fn prepare_probe(
        &mut self,
        from: ClientId,
        probe: Probe,
        byte_limit: usize,
        received_at: HostTime,
    ) -> Option<ProbeResponse> {
        let connection = self.members.get_mut(&from)?;
        let interval = connection.probe_interval_ns?;
        if !connection.online
            || connection.welcome_pending
            || connection
                .last_probe_at
                .is_some_and(|last| received_at.0.saturating_sub(last.0) < interval)
        {
            return None;
        }
        connection.last_probe_at = Some(received_at);
        Some(ProbeResponse {
            epoch: self.epoch,
            rev: self.rev,
            probe,
            received_at,
            byte_limit,
        })
    }

    fn next_rev(&self) -> Result<Rev, RoomError> {
        increment_rev(self.rev)
    }

    fn frame_at(&self, rev: Rev, message: ServerMessage) -> Result<Arc<[u8]>, CodecError> {
        encode_shared(&Envelope::new(self.epoch, rev, message))
    }

    pub(crate) fn snapshot_frame(&self, welcome: bool) -> Result<Arc<[u8]>, CodecError> {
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

    pub(crate) fn needs_welcome(&self, client: ClientId) -> bool {
        self.members
            .get(&client)
            .is_some_and(|member| member.welcome_pending)
    }

    pub(crate) fn restart_notice(&self, retry_after_ms: u32) -> Result<Arc<[u8]>, RoomError> {
        Ok(self.frame_at(
            self.rev,
            ServerMessage::ServerRestarting(ServerRestarting { retry_after_ms }),
        )?)
    }

    fn send_snapshot_to(&mut self, client_id: ClientId) -> Result<(), RoomError> {
        let connection = self.members.get(&client_id).ok_or(RoomError::NotJoined)?;
        let frame = self.snapshot_frame(connection.welcome_pending)?;
        if let Some(connection) = self.members.get_mut(&client_id) {
            connection.replace_outbox(&frame, self.config.outbox_capacity);
        }
        Ok(())
    }

    fn publish_host_change(&mut self, change: &Arc<[u8]>) -> Result<(), RoomError> {
        let welcome = self
            .members
            .values()
            .any(|peer| peer.online && peer.welcome_pending)
            .then(|| self.snapshot_frame(true))
            .transpose()?;
        let capacity = self.config.outbox_capacity;
        let resync = (capacity > 1)
            .then(|| self.snapshot_frame(false))
            .transpose()?;
        for peer in self.members.values_mut().filter(|peer| peer.online) {
            if peer.welcome_pending {
                peer.outbox.clear();
                peer.outbox.extend(welcome.iter().cloned());
            } else {
                if peer.outbox.len() + 1 + usize::from(resync.is_some()) > capacity {
                    peer.outbox.clear();
                }
                peer.outbox.push_back(Arc::clone(change));
                // A one-frame outbox queues the snapshot after its writer
                // takes HostChanged.
                peer.pending_host_change = Some(Arc::clone(change));
                peer.outbox.extend(resync.iter().cloned());
            }
        }
        Ok(())
    }

    fn publish(&mut self, update: Option<Arc<[u8]>>) -> Result<(), RoomError> {
        self.publish_with_fallback(update, |_| true)
    }

    fn publish_with_fallback(
        &mut self,
        update: Option<Arc<[u8]>>,
        supports_update: impl Fn(&Connection) -> bool,
    ) -> Result<(), RoomError> {
        let has_welcomes = self
            .members
            .values()
            .any(|member| member.online && member.welcome_pending);
        let needs_resync = self.members.values().any(|member| {
            member.online
                && !member.welcome_pending
                && (update.is_none()
                    || !supports_update(member)
                    || member.outbox.len() >= self.config.outbox_capacity)
        });
        let welcome = has_welcomes
            .then(|| self.snapshot_frame(true))
            .transpose()?;
        let resync = needs_resync
            .then(|| self.snapshot_frame(false))
            .transpose()?;
        for connection in self.members.values_mut().filter(|member| member.online) {
            let replacement = if connection.welcome_pending {
                welcome.as_ref()
            } else if connection.outbox.len() >= self.config.outbox_capacity {
                resync.as_ref()
            } else {
                None
            };
            if let Some(frame) = replacement {
                connection.replace_outbox(frame, self.config.outbox_capacity);
            } else if let Some(frame) = update
                .as_ref()
                .filter(|_| supports_update(connection))
                .or(resync.as_ref())
            {
                connection.outbox.push_back(Arc::clone(frame));
            }
        }
        Ok(())
    }
}

fn is_resync_request(message: &ClientMessage) -> bool {
    matches!(message, ClientMessage::Extension(extension)
        if extension.name == RESYNC_REQUEST_EXTENSION && extension.payload.is_empty())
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

#[cfg(test)]
mod tests {
    use super::*;
    use lmp_core::message::{Caps, ClockRequest, ProbeTransport, VersionRange};

    const HOST: ClientId = ClientId([1; 16]);
    const HOST_SECRET: MembershipSecret = MembershipSecret::new([1; 32]);

    fn admit(
        room: &mut Room,
        id: ClientId,
        resume: Option<MembershipSecret>,
        now: HostTime,
    ) -> Result<(), RoomError> {
        room.admit_connection(
            id,
            Envelope::new(
                Epoch(0),
                Rev(0),
                ClientMessage::Hello(Hello {
                    client_id: id,
                    caps: Caps {
                        versions: VersionRange {
                            min: PROTOCOL_VERSION,
                            max: PROTOCOL_VERSION,
                        },
                        profiles: vec![Profile::ControlOnly],
                        host_modes: vec![HostMode::SingleHost],
                        extensions: Vec::new(),
                    },
                    clock_req: ClockRequest {
                        transport: ProbeTransport::Datagram,
                        max_probe_hz: 1,
                    },
                }),
            ),
            Some(Admission {
                proof: MembershipProof { resume, join: None },
                initial_secret: MembershipSecret::new([id.0[0]; 32]),
            }),
            now,
        )?;
        assert!(room.pop_for(id).is_some(), "member must receive Welcome");
        Ok(())
    }

    fn make_ready(room: &mut Room, id: ClientId) -> Result<(), RoomError> {
        room.set_ready(
            id,
            SetReady {
                ready: true,
                buffered_until: None,
            },
            room.rev,
            room.now,
        )
    }

    #[test]
    fn skipping_the_last_song_cancels_a_pending_seek_before_a_refill() -> Result<(), RoomError> {
        let (_, mut room) = Room::new(RoomId("refill".into()), RoomConfig::default());
        let now = HostTime(0);
        admit(&mut room, HOST, None, now)?;
        let song = Content {
            provider: "local".into(),
            id: "song".into(),
            duration_hint: None,
            fingerprint: None,
        };
        room.suggest(HOST, song.clone())?;
        room.begin_seek(PosMs(15_000), HostTime(NANOS_PER_SECOND), now)?;
        room.intent(
            HOST,
            Intent {
                action: PlayAction::SkipNext,
                at_host_time: Some(now),
            },
            now,
        )?;
        assert!(room.queue.is_empty());
        room.suggest(HOST, song)?;
        room.advance_time(HostTime(8 * NANOS_PER_SECOND))?;
        assert_eq!(room.snapshot().state, PlaybackState::Paused);
        assert_eq!(room.active.base_pos_ms, PosMs(0));
        assert!(room.pending.is_none());
        Ok(())
    }

    fn room_with_two_tracks(id: &RoomId) -> Result<Room, RoomError> {
        let (_, mut room) = Room::new(id.clone(), RoomConfig::default());
        admit(&mut room, HOST, None, HostTime(0))?;
        for track in ["first", "second"] {
            room.suggest(
                HOST,
                Content {
                    provider: "local".into(),
                    id: track.into(),
                    duration_hint: None,
                    fingerprint: None,
                },
            )?;
        }
        Ok(room)
    }

    fn restart_from_database(
        room: &Room,
        at: HostTime,
    ) -> Result<(Room, Rev), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = crate::storage::RoomStore::open(directory.path())?;
        let database = store.checkpoint_db()?;
        let through = Rev(room.rev.0 + 16);
        database.save(&room.checkpoint(room.now, None), through)?;
        let saved = database.load(&room.id)?.ok_or("missing checkpoint")?;
        let (_, mut restored) = Room::new(room.id.clone(), RoomConfig::default());
        restored.restore_checkpoint(saved.checkpoint, saved.through, at, true)?;
        Ok((restored, through))
    }

    #[test]
    fn upgrading_v011_skips_preserves_the_head_after_a_seek()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::RoomStore;

        let directory = tempfile::tempdir()?;
        let store = RoomStore::open(directory.path())?;
        let database = store.checkpoint_db()?;
        let deadline = HostTime(3 * NANOS_PER_SECOND);
        let rate = Rate(1_500_000);
        for name in ["no-seek", "pending", "resumed", "resumed-and-appended"] {
            let id = RoomId(name.into());
            let mut room = room_with_two_tracks(&id)?;
            room.intent(
                HOST,
                Intent {
                    action: PlayAction::SkipNext,
                    at_host_time: Some(deadline),
                },
                HostTime(0),
            )?;
            if name != "no-seek" {
                room.begin_seek(PosMs(15_000), HostTime(NANOS_PER_SECOND), HostTime(0))?;
            }
            if matches!(name, "resumed" | "resumed-and-appended") {
                room.advance_time(HostTime(NANOS_PER_SECOND))?;
                make_ready(&mut room, HOST)?;
                room.advance_time(HostTime(2 * NANOS_PER_SECOND))?;
                assert!(room.seek.is_none());
            }
            if name == "resumed-and-appended" {
                room.suggest(HOST, room.queue[0].content.clone())?;
            }

            // v0.1.1 wrote variant 0, nominal rate and the unbound deadline.
            // Encode those bytes independently of the current suffix writer.
            let checkpoint = room.checkpoint(room.now, None);
            let through = Rev(room.rev.0 + 16);
            let record = (&checkpoint, &checkpoint.election, through);
            let bytes = postcard::to_allocvec(&(record, 0_u8, rate, Some(deadline)))?;
            let batch = database.batch()?;
            batch.insert_new(&id, &bytes)?;
            batch.commit()?;
            let saved = database.load(&id)?.ok_or("missing v0.1.1 record")?;
            let (_, mut restored) = Room::new(id, RoomConfig::default());
            let later = HostTime(8 * NANOS_PER_SECOND);
            restored.restore_checkpoint(saved.checkpoint, saved.through, later, true)?;
            let skipped = usize::from(name == "no-seek");
            assert_eq!(restored.queue, room.queue[skipped..], "{name}");
            assert_eq!(restored.playback.nominal_rate, rate);
            if skipped == 0 {
                assert_eq!(restored.latest_timeline().base_pos_ms, PosMs(15_000));
            }
        }
        Ok(())
    }

    #[test]
    fn a_stale_timer_neither_wakes_the_room_nor_survives_restore()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = RoomId("stale-skip".into());
        let mut room = room_with_two_tracks(&id)?;
        let now = HostTime(0);
        let seek_at = HostTime(2 * NANOS_PER_SECOND);
        let old = PendingSkip {
            at: HostTime(NANOS_PER_SECOND),
            media_rev: room.readiness_rev,
        };
        room.begin_seek(PosMs(15_000), seek_at, now)?;
        // Simulate a timer retained by a path that missed eager cancellation.
        room.playback.skip = Some(old);
        assert_eq!(room.next_tick_at(), Some(seek_at));

        let (mut restored, _) = restart_from_database(&room, now)?;
        assert!(restored.playback.skip.is_none());
        for instance in [&mut room, &mut restored] {
            instance.advance_time(old.at)?;
            assert_eq!(instance.queue.len(), 2);
        }
        Ok(())
    }

    #[test]
    fn a_skip_from_a_future_media_revision_is_invalid() -> Result<(), RoomError> {
        let id = RoomId("invalid-skip".into());
        let room = room_with_two_tracks(&id)?;
        let now = HostTime(0);
        let mut saved = room.checkpoint(now, None);
        // The tail append advanced the room, but did not change the head.
        assert!(room.rev > room.readiness_rev);
        saved.playback.skip = Some(PendingSkip {
            at: now,
            media_rev: room.rev,
        });
        let (_, mut restored) = Room::new(id, RoomConfig::default());
        assert!(matches!(
            restored.restore_checkpoint(saved, room.rev, now, true),
            Err(RoomError::InvalidCheckpoint(_))
        ));
        Ok(())
    }

    #[test]
    fn a_timer_scheduled_during_a_seek_survives_a_checkpoint()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = RoomId("post-seek-skip".into());
        let mut room = room_with_two_tracks(&id)?;
        let now = HostTime(0);
        let deadline = HostTime(3 * NANOS_PER_SECOND);
        room.begin_seek(PosMs(15_000), HostTime(NANOS_PER_SECOND), now)?;
        room.intent(
            HOST,
            Intent {
                action: PlayAction::SkipNext,
                at_host_time: Some(deadline),
            },
            now,
        )?;
        let (mut restored, _) = restart_from_database(&room, HostTime(deadline.0 - 1))?;
        assert_eq!(restored.queue, room.queue);
        restored.advance_time(deadline)?;
        assert_eq!(restored.queue, room.queue[1..]);
        Ok(())
    }

    #[test]
    fn a_paused_rate_and_overdue_skip_survive_a_checkpoint()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = RoomId("paused-skip".into());
        let mut room = room_with_two_tracks(&id)?;
        let now = HostTime(0);
        let rate = Rate(2_000_000);
        // Ordinary timeline changes must leave the scheduled skip armed.
        for action in [
            PlayAction::SkipNext,
            PlayAction::Play,
            PlayAction::SetRate { rate },
            PlayAction::Pause,
        ] {
            let at_host_time = (action != PlayAction::SkipNext).then_some(now);
            room.intent(
                HOST,
                Intent {
                    action,
                    at_host_time,
                },
                now,
            )?;
        }
        assert_eq!(room.next_tick_at(), Some(HostTime(BEST_EFFORT_LEAD_NS)));

        let later = HostTime(NANOS_PER_SECOND);
        let (mut restored, through) = restart_from_database(&room, later)?;
        assert_eq!(restored.queue, room.queue[1..]);
        assert_eq!(restored.active.rate, Rate::ZERO);
        assert_eq!(
            restored.active.base_host_time,
            HostTime(BEST_EFFORT_LEAD_NS)
        );
        assert!(restored.active.rev > through);
        assert!(restored.playback.skip.is_none());
        admit(&mut restored, HOST, Some(HOST_SECRET), later)?;
        restored.intent(
            HOST,
            Intent {
                action: PlayAction::Play,
                at_host_time: Some(later),
            },
            later,
        )?;
        assert_eq!(restored.active.rate, rate);
        assert_eq!(restored.active.base_pos_ms, PosMs(0));
        Ok(())
    }

    #[test]
    fn a_checkpoint_preserves_both_anchors_and_expires_unrestored_members()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::room::checkpoint::BootTime;
        use crate::storage::RoomStore;

        let id = RoomId("checkpoint".into());
        let (_, mut room) = Room::new(id.clone(), RoomConfig::default());
        let guest = ClientId([2; 16]);
        admit(&mut room, HOST, None, HostTime(0))?;
        admit(&mut room, guest, None, HostTime(0))?;
        room.suggest(
            HOST,
            Content {
                provider: "local".into(),
                id: "checkpoint-track".into(),
                duration_hint: None,
                fingerprint: None,
            },
        )?;
        room.intent(
            HOST,
            Intent {
                action: PlayAction::Play,
                at_host_time: Some(HostTime(NANOS_PER_SECOND)),
            },
            HostTime(0),
        )?;
        let saved_at = HostTime(2 * NANOS_PER_SECOND);
        room.advance_time(saved_at)?;
        room.intent(
            HOST,
            Intent {
                action: PlayAction::Pause,
                at_host_time: Some(HostTime(10 * NANOS_PER_SECOND)),
            },
            saved_at,
        )?;
        let boot = BootTime {
            id: "test-boot".into(),
            namespace: Some("original-timens".into()),
            nanos: 100 * NANOS_PER_SECOND,
        };
        let storage = tempfile::tempdir()?;
        let store = RoomStore::open(storage.path())?;
        let advanced = BootTime {
            id: boot.id.clone(),
            namespace: boot.namespace.clone(),
            nanos: boot.nanos + NANOS_PER_SECOND,
        };
        let rebooted = BootTime {
            id: "other-boot".into(),
            namespace: boot.namespace.clone(),
            nanos: advanced.nanos,
        };
        let migrated = BootTime {
            id: boot.id.clone(),
            namespace: Some("other-timens".into()),
            nanos: advanced.nanos,
        };
        store.save_legacy_checkpoint(&room.checkpoint(saved_at, Some(boot)))?;
        drop(store);

        let store = RoomStore::open(storage.path())?;
        let saved = store.load_checkpoint()?.ok_or("no saved checkpoint")?;
        assert_eq!(saved.elapsed_to(Some(&rebooted)), None);
        assert_eq!(saved.elapsed_to(Some(&migrated)), None);
        assert_eq!(saved.room_time_after(0)?, saved_at);
        let elapsed = saved
            .elapsed_to(Some(&advanced))
            .ok_or("missing same-boot elapsed time")?;
        let now = saved.room_time_after(elapsed)?;
        assert_eq!(now, HostTime(3 * NANOS_PER_SECOND));
        let (_, mut restored) = Room::new(id, RoomConfig::default());
        restored.restore_checkpoint(saved, room.rev, now, true)?;
        assert_eq!(restored.active, room.active);
        assert_eq!(restored.pending, room.pending);
        assert_eq!(restored.queue, room.queue);
        assert_eq!(restored.epoch, Epoch(room.epoch.0 + 1));
        assert_eq!(restored.rev, Rev(room.rev.0 + 1));
        assert_eq!(restored.snapshot().host, Some(HOST));
        assert!(!restored.members[&HOST].online);
        admit(&mut restored, HOST, Some(HOST_SECRET), HostTime(now.0 + 1))?;
        restored.advance_time(HostTime(now.0 + HOST_SILENCE_NS))?;
        assert_eq!(restored.snapshot().host, Some(HOST));
        assert!(!restored.members.contains_key(&guest));
        assert_eq!(Some(restored.active), room.pending);
        Ok(())
    }

    #[test]
    fn an_existing_queue_keeps_its_storage_budget_when_epoch_encoding_grows()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = RoomId("full-queue".into());
        let config = RoomConfig {
            max_members: 1,
            ..RoomConfig::default()
        };
        let (_, mut room) = Room::new(id.clone(), config);
        admit(&mut room, HOST, None, HostTime(0))?;
        let budget = room.queue_frame_budget.ok_or("missing queue budget")?;
        let mut track = Content {
            provider: "local".into(),
            id: "a".repeat(budget / 2),
            duration_hint: None,
            fingerprint: None,
        };
        let rev = room.next_rev()?;
        let sample = Envelope::new(
            Epoch(0),
            rev,
            ServerMessage::QueueChanged(QueueChanged {
                tracks: vec![QueueEntry {
                    entry_id: rev.0,
                    content: track.clone(),
                    added_by: Some(HOST),
                }],
                rev,
            }),
        );
        let overhead = encode(&sample)?.len() - track.id.len();
        track.id = "a".repeat(budget - overhead);
        room.suggest(HOST, track)?;
        assert_eq!(room.queue.len(), 1);

        // The track was admitted with a one-byte epoch, before later transfers.
        room.epoch = Epoch(128);
        let saved = room.checkpoint(HostTime(0), None);
        let (_, mut restored) = Room::new(id, config);
        restored.restore_checkpoint(saved, room.rev, HostTime(0), false)?;
        assert_eq!(restored.queue, room.queue);
        assert_eq!(restored.epoch, Epoch(129));
        Ok(())
    }

    #[test]
    fn seek_resume_created_during_restore_uses_a_revision_above_the_ceiling()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = RoomId("restore-seek".into());
        let (_, mut room) = Room::new(id.clone(), RoomConfig::default());
        admit(&mut room, HOST, None, HostTime(0))?;
        room.suggest(
            HOST,
            Content {
                provider: "local".into(),
                id: "playing".into(),
                duration_hint: None,
                fingerprint: None,
            },
        )?;
        let playing_at = HostTime(NANOS_PER_SECOND);
        room.intent(
            HOST,
            Intent {
                action: PlayAction::Play,
                at_host_time: Some(playing_at),
            },
            HostTime(0),
        )?;
        room.advance_time(playing_at)?;
        // The checkpoint must not resurrect an end-of-track timer that
        // was superseded by the seek below.
        room.intent(
            HOST,
            Intent {
                action: PlayAction::SkipNext,
                at_host_time: Some(HostTime(3 * NANOS_PER_SECOND)),
            },
            playing_at,
        )?;
        room.begin_seek(PosMs(1_000), HostTime(2 * NANOS_PER_SECOND), playing_at)?;
        let saved = room.checkpoint(playing_at, None);
        let through = Rev(room.rev.0 + 16);
        let (_, mut restored) = Room::new(id, RoomConfig::default());
        restored.restore_checkpoint(saved, through, HostTime(8 * NANOS_PER_SECOND), true)?;
        let resume = restored.pending.ok_or("overdue seek did not resume")?;
        assert_eq!(resume.base_pos_ms, PosMs(1_000));
        assert_eq!(resume.rate, Rate::NORMAL);
        assert!(
            resume.rev > through,
            "restore reused a published timeline revision"
        );
        Ok(())
    }

    #[test]
    fn deputy_selection_uses_smoothed_rtt_then_client_id() -> Result<(), RoomError> {
        let (_, mut room) = Room::new(RoomId("deputies".into()), RoomConfig::default());
        admit(&mut room, HOST, None, HostTime(0))?;
        for (byte, rtt_ms) in [(2, 60), (4, 15), (3, 15)] {
            let id = ClientId([byte; 16]);
            admit(&mut room, id, None, HostTime(0))?;
            make_ready(&mut room, id)?;
            room.update_rtt(id, Duration::from_millis(rtt_ms));
        }
        let newcomer = ClientId([5; 16]);
        admit(&mut room, newcomer, None, HostTime(NANOS_PER_SECOND))?;
        make_ready(&mut room, newcomer)?;
        room.update_rtt(newcomer, Duration::ZERO);
        room.transport_closed(HOST, HostTime(2 * NANOS_PER_SECOND), true)?;
        assert_eq!(room.snapshot().host, Some(ClientId([3; 16])));
        assert_eq!(room.epoch, Epoch(1));
        Ok(())
    }

    #[test]
    fn a_ready_deputy_is_elected_after_finishing_its_minimum_tenure() -> Result<(), RoomError> {
        let (_, mut room) = Room::new(RoomId("young-deputy".into()), RoomConfig::default());
        let deputy = ClientId([2; 16]);
        admit(&mut room, HOST, None, HostTime(0))?;
        admit(&mut room, deputy, None, HostTime(1))?;
        make_ready(&mut room, deputy)?;
        let timeline = room.snapshot().timeline;

        room.transport_closed(HOST, HostTime(10), true)?;
        assert_eq!(room.snapshot().host, None);
        let eligible = HostTime(2 * NANOS_PER_SECOND + 1);
        assert_eq!(room.next_tick_at(), Some(eligible));
        room.advance_time(HostTime(eligible.0 - 1))?;
        assert_eq!(room.snapshot().host, None);
        room.advance_time(eligible)?;
        assert_eq!(room.snapshot().host, Some(deputy));
        assert_eq!(room.snapshot().timeline, timeline);
        Ok(())
    }

    #[test]
    fn a_deferred_deputy_and_its_tenure_survive_a_checkpoint()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::RoomStore;

        let id = RoomId("deferred-checkpoint".into());
        let deputy = ClientId([2; 16]);
        let (_, mut room) = Room::new(id.clone(), RoomConfig::default());
        admit(&mut room, HOST, None, HostTime(0))?;
        admit(&mut room, deputy, None, HostTime(1))?;
        make_ready(&mut room, deputy)?;
        let stopped_at = HostTime(10);
        room.transport_closed(HOST, stopped_at, true)?;
        assert_eq!(room.snapshot().host, None);

        let directory = tempfile::tempdir()?;
        let store = RoomStore::open(directory.path())?;
        let database = store.checkpoint_db()?;
        database.save(&room.checkpoint(stopped_at, None), room.rev)?;
        let saved = database.load(&id)?.ok_or("missing checkpoint")?;
        let (_, mut restored) = Room::new(id, RoomConfig::default());
        let restore_at = HostTime(NANOS_PER_SECOND);
        restored.restore_checkpoint(saved.checkpoint, saved.through, restore_at, false)?;
        admit(
            &mut restored,
            deputy,
            Some(MembershipSecret::new([2; 32])),
            restore_at,
        )?;
        make_ready(&mut restored, deputy)?;
        let eligible = HostTime(2 * NANOS_PER_SECOND + 1);
        assert_eq!(restored.snapshot().host, None);
        assert_eq!(restored.next_deputy_at(), Some(eligible));
        restored.advance_time(eligible)?;
        assert_eq!(restored.snapshot().host, Some(deputy));
        Ok(())
    }

    #[test]
    fn only_credentialed_replacements_spend_the_existing_identity_budget() -> Result<(), RoomError>
    {
        let (_, mut room) = Room::new(RoomId("identity-budget".into()), RoomConfig::default());
        let now = HostTime(0);
        admit(&mut room, HOST, None, now)?;
        for _ in 0..8 {
            assert!(matches!(
                admit(&mut room, HOST, None, now),
                Err(RoomError::AlreadyJoined)
            ));
        }
        for _ in 0..3 {
            admit(&mut room, HOST, Some(HOST_SECRET), now)?;
        }
        assert!(matches!(
            admit(&mut room, HOST, Some(HOST_SECRET), now),
            Err(RoomError::AdmissionRateLimited)
        ));
        assert_eq!(room.snapshot().host, Some(HOST));
        admit(
            &mut room,
            HOST,
            Some(HOST_SECRET),
            HostTime(NANOS_PER_SECOND),
        )?;
        Ok(())
    }

    #[test]
    fn control_budget_survives_authenticated_connection_replacement() -> Result<(), RoomError> {
        let (_, mut room) = Room::new(RoomId("control-budget".into()), RoomConfig::default());
        let now = HostTime(0);
        admit(&mut room, HOST, None, now)?;
        let suggest = ClientMessage::Suggest(lmp_core::message::Suggest {
            track: Content {
                provider: "local".into(),
                id: "fixture".into(),
                duration_hint: None,
                fingerprint: None,
            },
            client_seq: 0,
        });
        for _ in 0..32 {
            room.message(
                HOST,
                Envelope::new(Epoch(0), room.rev, suggest.clone()),
                now,
                now,
            )?;
        }
        admit(&mut room, HOST, Some(HOST_SECRET), now)?;
        let rejected = room.message(
            HOST,
            Envelope::new(Epoch(0), room.rev, suggest.clone()),
            now,
            now,
        );
        assert!(matches!(rejected, Err(RoomError::ControlRateLimited)));
        assert_eq!(room.snapshot().queue.len(), 32);
        let next = HostTime(62_500_000);
        room.message(HOST, Envelope::new(Epoch(0), room.rev, suggest), next, next)?;
        assert_eq!(room.snapshot().queue.len(), 33);
        Ok(())
    }

    #[test]
    fn datagram_probe_replies_fit_the_request_and_obey_the_negotiated_rate() -> Result<(), RoomError>
    {
        let (_, mut room) = Room::new(RoomId("probe-budget".into()), RoomConfig::default());
        admit(&mut room, HOST, None, HostTime(0))?;
        let now = HostTime(2 * NANOS_PER_SECOND);
        let envelope = Envelope::new(
            Epoch(0),
            room.rev,
            ClientMessage::Probe(Probe { seq: 1, t0: 0 }),
        );
        let compact_len = encode(&envelope)?.len();
        let padded_len = lmp_quic::PROBE_DATAGRAM_SIZE;
        let Some(too_small) = room.receive_probe(HOST, envelope.clone(), compact_len, now) else {
            panic!("first probe should be admitted");
        };
        assert!(too_small.encode(now)?.is_none());
        assert!(
            room.receive_probe(HOST, envelope.clone(), padded_len, now)
                .is_none()
        );
        let next = HostTime(now.0 + NANOS_PER_SECOND);
        let Some(reply) = room.receive_probe(HOST, envelope, padded_len, next) else {
            panic!("probe should be admitted after the interval");
        };
        let sent_at = HostTime(next.0 + 400_000);
        let Some(encoded) = reply.encode(sent_at)? else {
            panic!("reply should fit within padded request");
        };
        assert!(encoded.len() <= padded_len);
        assert!(matches!(
            lmp_core::codec::decode::<ServerMessage>(&encoded)?.body,
            ServerMessage::ProbeReply(ProbeReply { t1, t2, .. }) if (t1, t2) == (next, sent_at)
        ));
        Ok(())
    }

    #[test]
    fn a_deputy_disconnecting_at_the_silence_deadline_is_ineligible() -> Result<(), RoomError> {
        let (_, mut room) = Room::new(RoomId("departure".into()), RoomConfig::default());
        let deputy = ClientId([2; 16]);
        admit(&mut room, HOST, None, HostTime(0))?;
        admit(&mut room, deputy, None, HostTime(0))?;
        make_ready(&mut room, deputy)?;

        room.transport_closed(deputy, HostTime(HOST_SILENCE_NS), false)?;
        assert_eq!(room.snapshot().host, None);
        assert_eq!(room.epoch, Epoch(1));
        Ok(())
    }

    #[test]
    fn an_in_time_message_waiting_in_the_inbox_extends_the_host_lease() -> Result<(), RoomError> {
        let (_, mut room) = Room::new(RoomId("inbox".into()), RoomConfig::default());
        admit(&mut room, HOST, None, HostTime(0))?;
        let probe = Envelope::new(
            Epoch(0),
            room.rev,
            ClientMessage::Probe(Probe { seq: 1, t0: 0 }),
        );
        room.message(
            HOST,
            probe,
            HostTime(HOST_SILENCE_NS - 1),
            HostTime(HOST_SILENCE_NS + 1),
        )?;
        assert_eq!(room.snapshot().host, Some(HOST));
        assert_eq!(room.epoch, Epoch(0));
        Ok(())
    }

    #[test]
    fn a_one_frame_outbox_delivers_the_host_change_before_the_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let config = RoomConfig {
            outbox_capacity: 1,
            ..RoomConfig::default()
        };
        let (_, mut room) = Room::new(RoomId("one-frame".into()), config);
        let deputy = ClientId([2; 16]);
        admit(&mut room, HOST, None, HostTime(0))?;
        admit(&mut room, deputy, None, HostTime(0))?;
        make_ready(&mut room, deputy)?;
        room.pop_for(deputy);

        room.transport_closed(HOST, HostTime(2 * NANOS_PER_SECOND), true)?;
        room.send_snapshot_to(deputy)?;
        let frame = room.pop_for(deputy).ok_or("missing HostChanged")?;
        let change = lmp_core::codec::decode::<ServerMessage>(&frame)?;
        assert!(
            matches!(change.body, ServerMessage::HostChanged(event) if event.reason == HostChangeReason::HostLeft)
        );
        let frame = room.pop_for(deputy).ok_or("missing Resync")?;
        let update = lmp_core::codec::decode::<ServerMessage>(&frame)?;
        assert_eq!((update.epoch, update.rev), (change.epoch, change.rev));
        assert!(
            matches!(update.body, ServerMessage::Resync(resync) if resync.snapshot.host == Some(deputy))
        );
        Ok(())
    }

    #[test]
    fn a_live_former_host_has_to_reauthenticate_before_reclaiming() -> Result<(), RoomError> {
        let (_, mut room) = Room::new(RoomId("stalled".into()), RoomConfig::default());
        let deputy = ClientId([2; 16]);
        admit(&mut room, HOST, None, HostTime(0))?;
        admit(&mut room, deputy, None, HostTime(0))?;
        make_ready(&mut room, deputy)?;

        // A transport can die before the LMP silence deadline, then be resumed.
        room.transport_closed(HOST, HostTime(1), false)?;
        assert_eq!(room.snapshot().host, Some(HOST));
        let restored_at = HostTime(HOST_SILENCE_NS - 1);
        admit(&mut room, HOST, Some(HOST_SECRET), restored_at)?;
        assert_eq!(room.epoch, Epoch(0));
        room.advance_time(HostTime(HOST_SILENCE_NS))?;
        assert_eq!(room.snapshot().host, Some(HOST));
        let failover_at = HostTime(restored_at.0 + HOST_SILENCE_NS);
        room.advance_time(failover_at)?;
        assert_eq!(room.snapshot().host, Some(deputy));
        room.reclaim(HOST, failover_at)?;
        assert_eq!(room.snapshot().host, Some(deputy));
        assert!(matches!(
            admit(
                &mut room,
                HOST,
                Some(MembershipSecret::new([0; 32])),
                failover_at
            ),
            Err(RoomError::AlreadyJoined)
        ));

        admit(&mut room, HOST, Some(HOST_SECRET), failover_at)?;
        room.transport_closed(deputy, failover_at, false)?;
        assert!(room.members.contains_key(&deputy));
        room.reclaim(HOST, failover_at)?;
        assert_eq!(room.snapshot().host, Some(HOST));
        assert!(!room.members.contains_key(&deputy));
        assert_eq!(room.epoch, Epoch(2));
        room.reclaim(HOST, failover_at)?;
        assert_eq!(room.epoch, Epoch(2));
        Ok(())
    }

    #[test]
    fn the_reclaim_window_expires_even_after_the_former_host_has_rejoined() -> Result<(), RoomError>
    {
        let (_, mut room) = Room::new(RoomId("expiry".into()), RoomConfig::default());
        admit(&mut room, HOST, None, HostTime(0))?;
        room.transport_closed(HOST, HostTime(1), false)?;
        room.advance_time(HostTime(HOST_SILENCE_NS))?;
        assert!(room.snapshot().members.is_empty());
        let expires_at = HostTime(HOST_SILENCE_NS + HOST_RECLAIM_NS);
        let last_chance = HostTime(expires_at.0 - 1);
        assert!(matches!(
            admit(&mut room, HOST, None, last_chance),
            Err(RoomError::AdmissionDenied)
        ));
        admit(&mut room, HOST, Some(HOST_SECRET), last_chance)?;
        assert_eq!(room.snapshot().host, None);
        room.reclaim(HOST, expires_at)?;
        assert_eq!(room.epoch, Epoch(1));
        assert_eq!(room.snapshot().host, None);
        Ok(())
    }
}
