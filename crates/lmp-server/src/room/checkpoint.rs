//! Room state that survives server restart or migration.

use serde::{Deserialize, Serialize};

use super::*;

#[derive(Deserialize, Serialize)]
pub(crate) struct BootTime {
    pub(crate) id: String,
    pub(crate) namespace: Option<String>,
    pub(crate) nanos: u64,
}

impl BootTime {
    pub(crate) fn sample() -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
            let id = boot.trim();
            if id.len() != 36 {
                return None;
            }
            let namespace = match std::fs::read_link("/proc/self/ns/time") {
                Ok(path) => Some(path.into_os_string().into_string().ok()?),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return None,
            };
            Some(Self {
                id: id.into(),
                namespace,
                nanos: monotonic_nanos()?,
            })
        }
        #[cfg(not(target_os = "linux"))]
        None
    }

    pub(crate) fn resample(&self) -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            Some(Self {
                id: self.id.clone(),
                namespace: self.namespace.clone(),
                nanos: monotonic_nanos()?,
            })
        }
        #[cfg(not(target_os = "linux"))]
        None
    }
}

#[cfg(target_os = "linux")]
fn monotonic_nanos() -> Option<u64> {
    use rustix::time::{ClockId, clock_gettime};

    let time = clock_gettime(ClockId::Monotonic);
    u64::try_from(time.tv_sec)
        .ok()?
        .checked_mul(NANOS_PER_SECOND)?
        .checked_add(u64::try_from(time.tv_nsec).ok()?)
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Checkpoint {
    room: RoomId,
    epoch: Epoch,
    rev: Rev,
    room_time: HostTime,
    boot_time: Option<BootTime>,
    host: Option<ClientId>,
    members: Vec<(ClientId, [u8; 32])>,
    grants: Vec<(ClientId, [u8; 32], HostTime, Epoch)>,
    queue: Vec<QueueEntry>,
    queue_rev: Rev,
    readiness_rev: Rev,
    active: Timeline,
    pending: Option<Timeline>,
    seek: Option<SeekPhase>,
    // Format 2 stores this alongside the version 1 payload.
    #[serde(skip)]
    pub(crate) election: ElectionCheckpoint,
    // Optional redb suffix. Older rooms use normal speed and have no skip timer.
    #[serde(skip)]
    pub(crate) playback: PlaybackOptions,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct ElectionCheckpoint {
    pub(crate) waiting_for_deputy: Option<ClientId>,
    pub(crate) joined_at: Vec<(ClientId, HostTime)>,
}

impl Checkpoint {
    pub(crate) const fn room_id(&self) -> &RoomId {
        &self.room
    }

    pub(crate) const fn version(&self) -> (Epoch, Rev) {
        (self.epoch, self.rev)
    }

    pub(crate) fn legacy_skip(&self, at: HostTime) -> Option<PendingSkip> {
        // v0.1.1 kept the deadline even across a seek. A completed seek has
        // a newer resume timeline, and appending can hide it behind queue_rev.
        // Keep only timers whose readiness reset can be traced to the head.
        // An empty queue with a timer is still rejected during restore.
        if let Some(head) = self.queue.first() {
            let head_reset = self.readiness_rev.0 == head.entry_id
                || self.readiness_rev == self.queue_rev
                || self.readiness_rev == self.active.rev;
            if self.seek.is_some() || !head_reset {
                return None;
            }
        }
        Some(PendingSkip {
            at,
            media_rev: self.readiness_rev,
        })
    }

    pub(crate) fn elapsed_to(&self, current: Option<&BootTime>) -> Option<u64> {
        let saved = self.boot_time.as_ref()?;
        let current = current
            .filter(|current| current.id == saved.id && current.namespace == saved.namespace)?;
        current.nanos.checked_sub(saved.nanos)
    }

    pub(crate) fn room_time_after(&self, downtime: u64) -> Result<HostTime, RoomError> {
        self.room_time
            .0
            .checked_add(downtime)
            .map(HostTime)
            .ok_or(RoomError::InvalidCheckpoint("room clock exhausted"))
    }
}

impl Room {
    pub(crate) const fn version(&self) -> (Epoch, Rev) {
        (self.epoch, self.rev)
    }

    pub(crate) fn checkpoint(
        &self,
        room_time: HostTime,
        boot_time: Option<BootTime>,
    ) -> Checkpoint {
        let host = self.host.map(|host| host.client_id).filter(|id| {
            self.members
                .get(id)
                .is_some_and(|member| member.resume_secret.is_some())
        });
        Checkpoint {
            room: self.id.clone(),
            epoch: self.epoch,
            rev: self.rev,
            room_time,
            boot_time,
            host,
            members: self
                .members
                .iter()
                .filter_map(|(&id, connection)| Some((id, connection.resume_secret?.to_bytes())))
                .collect(),
            grants: self
                .reclaim_grants
                .iter()
                .filter(|(_, grant)| grant.expires_at > room_time)
                .map(|(&id, grant)| (id, grant.secret.to_bytes(), grant.expires_at, grant.epoch))
                .collect(),
            queue: self.queue.clone(),
            queue_rev: self.queue_rev,
            readiness_rev: self.readiness_rev,
            active: self.active,
            pending: self.pending,
            seek: self.seek,
            playback: self.playback,
            election: ElectionCheckpoint {
                waiting_for_deputy: self.waiting_for_deputy,
                joined_at: self
                    .members
                    .iter()
                    .filter_map(|(&id, member)| {
                        member.resume_secret.map(|_| (id, member.joined_at))
                    })
                    .collect(),
            },
        }
    }

    pub(crate) fn restore_checkpoint(
        &mut self,
        saved: Checkpoint,
        published_through: Rev,
        now: HostTime,
        comparable_clock: bool,
    ) -> Result<(), RoomError> {
        if saved.room != self.id {
            return Err(RoomError::InvalidCheckpoint("room ID does not match"));
        }
        if saved.members.len() > self.config.max_members
            || saved.grants.len() > self.config.max_members
            || saved.queue.len() > MAX_QUEUE_ENTRIES
            || saved.election.joined_at.len() > saved.members.len()
        {
            return Err(RoomError::InvalidCheckpoint(
                "membership or queue limit is smaller than saved state",
            ));
        }
        if saved.queue_rev > saved.rev
            || saved.readiness_rev > saved.rev
            || saved.active.rev > saved.rev
            || saved
                .pending
                .is_some_and(|timeline| timeline.rev > saved.rev || timeline.rev < saved.active.rev)
            || saved
                .grants
                .iter()
                .any(|(_, _, _, epoch)| *epoch > saved.epoch)
            || saved.room_time > now
            || saved.active.base_host_time > saved.room_time
        {
            return Err(RoomError::InvalidCheckpoint(
                "invalid room counters or time",
            ));
        }
        if saved.host.is_some() && saved.election.waiting_for_deputy.is_some() {
            return Err(RoomError::InvalidCheckpoint(
                "hosted room has a deferred election",
            ));
        }
        if saved.playback.nominal_rate.is_stopped()
            || !saved.playback.nominal_rate.is_valid_playback()
            || saved
                .playback
                .skip
                .is_some_and(|skip| saved.queue.is_empty() || skip.media_rev > saved.readiness_rev)
        {
            return Err(RoomError::InvalidCheckpoint("invalid playback options"));
        }
        let epoch = saved
            .epoch
            .0
            .checked_add(1)
            .map(Epoch)
            .ok_or(RoomError::CounterExhausted)?;
        // Catching up expired timers can create a new timeline while restoring.
        // Its revision must come from above the pre-crash publication ceiling.
        let rev = increment_rev(saved.rev.max(published_through))?;
        let queue_budget = self.queue_frame_budget.ok_or(RoomError::SnapshotTooLarge)?;
        if !saved.queue.is_empty() {
            // The envelope epoch can grow independently of the saved queue.
            let queue_bytes = encode(&Envelope::new(
                Epoch(0),
                saved.queue_rev,
                ServerMessage::QueueChanged(QueueChanged {
                    tracks: saved.queue.clone(),
                    rev: saved.queue_rev,
                }),
            ))?;
            if queue_bytes.len() > queue_budget {
                return Err(RoomError::SnapshotTooLarge);
            }
        }
        let mut ages = BTreeMap::new();
        for (id, joined_at) in saved.election.joined_at {
            if joined_at > saved.room_time || ages.insert(id, joined_at).is_some() {
                return Err(RoomError::InvalidCheckpoint("invalid membership tenure"));
            }
        }
        let mut members = BTreeMap::new();
        for (id, secret) in saved.members {
            let joined_at = ages.remove(&id).unwrap_or(now);
            let member = Connection {
                online: false,
                ..Connection::new(id, Some(MembershipSecret::new(secret)), joined_at)
            };
            if members.insert(id, member).is_some() {
                return Err(RoomError::InvalidCheckpoint("duplicate member"));
            }
        }
        if !ages.is_empty() {
            return Err(RoomError::InvalidCheckpoint(
                "tenure record has no membership",
            ));
        }
        if saved.host.is_some_and(|id| !members.contains_key(&id)) {
            return Err(RoomError::InvalidCheckpoint("missing host membership"));
        }
        let mut grants = BTreeMap::new();
        for (id, secret, expires_at, epoch) in saved.grants {
            if comparable_clock
                && expires_at > now
                && grants
                    .insert(
                        id,
                        ReclaimGrant {
                            secret: MembershipSecret::new(secret),
                            expires_at,
                            epoch,
                        },
                    )
                    .is_some()
            {
                return Err(RoomError::InvalidCheckpoint("duplicate reclaim grant"));
            }
        }

        self.epoch = epoch;
        self.rev = rev;
        self.now = now;
        self.host = saved.host.map(|id| HostAuthority::new(id, now));
        self.waiting_for_deputy = saved.election.waiting_for_deputy;
        self.restored_members_until =
            (!members.is_empty()).then_some(HostTime(now.0.saturating_add(HOST_SILENCE_NS)));
        self.members = members;
        self.reclaim_grants = grants;
        self.queue = saved.queue;
        self.queue_rev = saved.queue_rev;
        self.readiness_rev = saved.readiness_rev;
        self.active = saved.active;
        self.pending = saved.pending;
        self.playback = PlaybackOptions {
            skip: saved
                .playback
                .skip
                .filter(|skip| skip.media_rev == saved.readiness_rev),
            ..saved.playback
        };
        self.seek = saved.seek;
        self.advance_time(now)?;
        self.snapshot_frame(true)?;
        Ok(())
    }
}
