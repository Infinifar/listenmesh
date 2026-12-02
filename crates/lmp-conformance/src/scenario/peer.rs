use std::net::SocketAddr;
use std::time::Duration;

use lmp_core::codec::{decode, encode};
use lmp_core::message::{
    Caps, ClientId, ClientMessage, ClockRequest, Envelope, Extension, Hello, HostMode,
    PROTOCOL_VERSION, Probe, ProbeReply, ProbeTransport, Profile, RESYNC_REQUEST_EXTENSION,
    ServerEnvelope, ServerMessage, SetReady, Snapshot, VersionRange,
};
use lmp_core::time::{Epoch, Rev};
use lmp_quic::{
    MEMBERSHIP_EXTENSION, MembershipProof, MembershipSecret, encode_probe_datagram, has_lmp_alpn,
    read_frame, write_frame,
};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use tokio::time::timeout;

use super::{IO_TIMEOUT, NAME, Result, require};

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Version {
    pub(super) epoch: Epoch,
    pub(super) rev: Rev,
}

pub(super) struct Peer {
    pub(super) connection: Connection,
    pub(super) resume: MembershipSecret,
    pub(super) version: Version,
    send: SendStream,
    recv: RecvStream,
}

impl Peer {
    pub(super) async fn join(
        endpoint: &Endpoint,
        addr: SocketAddr,
        client_id: ClientId,
        version: Version,
        proof: MembershipProof,
    ) -> Result<(Self, Snapshot)> {
        let connection = timeout(IO_TIMEOUT, endpoint.connect(addr, NAME)?).await??;
        require(
            has_lmp_alpn(&connection),
            "the server did not select LMP ALPN",
        )?;
        let resume = proof
            .resume
            .or_else(|| MembershipSecret::from_connection(&connection, client_id))
            .ok_or("no membership key from the TLS exporter")?;
        let (send, recv) = timeout(IO_TIMEOUT, connection.open_bi()).await??;
        let mut peer = Self {
            connection,
            resume,
            version,
            send,
            recv,
        };
        peer.send(ClientMessage::Hello(Hello {
            client_id,
            caps: Caps {
                versions: VersionRange {
                    min: PROTOCOL_VERSION,
                    max: PROTOCOL_VERSION,
                },
                profiles: vec![Profile::ControlOnly],
                host_modes: vec![HostMode::SingleHost],
                extensions: vec![MEMBERSHIP_EXTENSION.into(), RESYNC_REQUEST_EXTENSION.into()],
            },
            clock_req: ClockRequest {
                transport: ProbeTransport::Datagram,
                max_probe_hz: 10,
            },
        }))
        .await?;
        peer.send(ClientMessage::Extension(proof.into_extension()))
            .await?;
        let frame = timeout(IO_TIMEOUT, peer.receive()).await??;
        let ServerMessage::Welcome(welcome) = frame.body else {
            return Err("first server message was not Welcome".into());
        };
        require(
            welcome.epoch == frame.epoch,
            "Welcome epoch differs from the envelope",
        )?;
        Ok((peer, welcome.snapshot))
    }

    pub(super) async fn send(&mut self, body: ClientMessage) -> Result<()> {
        self.send_at(self.version.epoch, body).await
    }

    pub(super) async fn send_at(&mut self, epoch: Epoch, body: ClientMessage) -> Result<()> {
        let frame = encode(&Envelope::new(epoch, self.version.rev, body))?;
        timeout(IO_TIMEOUT, write_frame(&mut self.send, &frame)).await??;
        Ok(())
    }

    pub(super) async fn ready(&mut self) -> Result<()> {
        self.send(ClientMessage::SetReady(SetReady {
            ready: true,
            buffered_until: None,
        }))
        .await
    }

    pub(super) async fn resync(&mut self) -> Result<()> {
        self.send(ClientMessage::Extension(Extension {
            name: RESYNC_REQUEST_EXTENSION.into(),
            payload: Vec::new(),
        }))
        .await
    }

    pub(super) async fn probe(&self, seq: u32) -> Result<ProbeReply> {
        let probe = Probe {
            seq,
            t0: u64::from(seq),
        };
        let data = encode_probe_datagram(self.version.epoch, self.version.rev, probe)?;
        self.connection.send_datagram(data.into())?;
        let bytes = timeout(IO_TIMEOUT, self.connection.read_datagram()).await??;
        let reply = decode::<ServerMessage>(&bytes)?;
        let ServerMessage::ProbeReply(sample) = reply.body else {
            return Err("the datagram was not a ProbeReply".into());
        };
        require(
            reply.epoch == self.version.epoch
                && (sample.seq, sample.t0) == (probe.seq, probe.t0)
                && sample.t2 >= sample.t1,
            "the padded probe did not receive a matching datagram reply",
        )?;
        Ok(sample)
    }

    async fn receive(&mut self) -> Result<ServerEnvelope> {
        let bytes = read_frame(&mut self.recv)
            .await?
            .ok_or("control stream ended")?;
        let frame: ServerEnvelope = decode(&bytes)?;
        require(
            frame.epoch >= self.version.epoch && frame.rev >= self.version.rev,
            "server sent a control message behind the observed version",
        )?;
        self.version = Version {
            epoch: frame.epoch,
            rev: frame.rev,
        };
        Ok(frame)
    }

    pub(super) async fn until(
        &mut self,
        budget: Duration,
        description: &str,
        mut matches: impl FnMut(&ServerEnvelope) -> bool,
    ) -> Result<ServerEnvelope> {
        timeout(budget, async {
            loop {
                let frame = self.receive().await?;
                if matches(&frame) {
                    return Ok(frame);
                }
            }
        })
        .await
        .map_err(|_| format!("timed out waiting for {description}"))?
    }

    pub(super) async fn snapshot(
        &mut self,
        budget: Duration,
        description: &str,
        mut matches: impl FnMut(&Snapshot) -> bool,
    ) -> Result<Snapshot> {
        let frame = self.until(budget, description, |frame| {
            matches!(&frame.body, ServerMessage::Resync(resync) if matches(&resync.snapshot))
        }).await?;
        let ServerMessage::Resync(resync) = frame.body else {
            unreachable!("checked by predicate")
        };
        Ok(resync.snapshot)
    }
}
