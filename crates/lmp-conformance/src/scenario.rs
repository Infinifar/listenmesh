//! Interoperability assertions over real QUIC connections and external processes.

use std::error::Error;
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lmp_core::message::{
    ClientId, ClientMessage, Content, HostChangeReason, Intent, PlayAction, PlaybackState, Probe,
    ServerMessage, Snapshot, Suggest, Timeline,
};
use lmp_core::time::{Epoch, PosMs, Rate};
use lmp_core::timeline::position_at;
use lmp_quic::{
    MembershipProof, MembershipSecret, RESTART_CLOSE_CODE, client_endpoint, encode_probe_datagram,
};
use quinn::{Endpoint, rustls::pki_types::CertificateDer};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, sleep_until, timeout};

mod peer;
mod process;

use peer::{Peer, Version};
use process::Program;

pub(crate) type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const NAME: &str = "conformance.listenmesh.test";
const ROOM: &str = "conformance";
const TRACK: &str = "conformance.wav";
const SEEK: PosMs = PosMs(90_500);
const HOST: ClientId = ClientId([1; 16]);
const DEPUTY: ClientId = ClientId([2; 16]);

pub(crate) fn require(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

pub(crate) fn progress(message: &str) -> Result<()> {
    writeln!(io::stdout().lock(), "{message}")?;
    Ok(())
}

struct Fixture {
    certificate: PathBuf,
    token_file: PathBuf,
    state: PathBuf,
    token: MembershipSecret,
}

impl Fixture {
    fn new(directory: &Path) -> Result<Self> {
        let token_file = directory.join("room.token");
        let mut token = [0; 32];
        getrandom::fill(&mut token)?;
        std::fs::write(&token_file, token)?;
        Ok(Self {
            token_file,
            certificate: directory.join("room.der"),
            state: directory.join("state"),
            token: MembershipSecret::new(token),
        })
    }

    fn args(&self, action: &str, addr: &str) -> Vec<OsString> {
        vec![
            action.into(),
            addr.into(),
            ROOM.into(),
            NAME.into(),
            self.certificate.clone().into_os_string(),
            "--join-token-file".into(),
            self.token_file.clone().into_os_string(),
        ]
    }

    async fn server(&self, binary: &Path, addr: &str) -> Result<(Program, SocketAddr)> {
        let mut args = self.args("serve", addr);
        args.extend(["--state-dir".into(), self.state.clone().into_os_string()]);
        let mut server = Program::start(binary, &args)?;
        let line = server
            .line(IO_TIMEOUT, "listening address", |line| {
                line.starts_with("listening=")
            })
            .await?;
        let address: SocketAddr = line
            .strip_prefix("listening=")
            .and_then(|suffix| suffix.split_whitespace().next())
            .ok_or("invalid listening announcement")?
            .parse()?;
        require(
            address.ip().is_loopback() && address.port() != 0,
            "test server must listen on loopback",
        )?;
        server.drain_stdout();
        Ok((server, address))
    }

    fn proof(&self, resume: Option<MembershipSecret>) -> MembershipProof {
        MembershipProof {
            resume,
            join: resume.is_none().then_some(self.token),
        }
    }
}

fn intent(action: PlayAction) -> ClientMessage {
    ClientMessage::Intent(Intent {
        action,
        at_host_time: None,
    })
}

fn suggest(id: &str, client_seq: u32) -> ClientMessage {
    ClientMessage::Suggest(Suggest {
        track: Content {
            provider: "local".into(),
            id: id.into(),
            duration_hint: None,
            fingerprint: None,
        },
        client_seq,
    })
}

fn ready(snapshot: &Snapshot, id: ClientId) -> bool {
    snapshot
        .members
        .iter()
        .any(|member| member.client_id == id && member.ready)
}

fn playhead(line: &str) -> Option<PosMs> {
    if !line.contains(" track=\"conformance.wav\" host=false") {
        return None;
    }
    line.strip_prefix("position_ms=")
        .and_then(|suffix| suffix.split_whitespace().next())
        .and_then(|pos| pos.parse::<u64>().ok())
        .map(PosMs)
}

async fn seek_resume(peer: &mut Peer) -> Result<Timeline> {
    let frame = peer
        .until(IO_TIMEOUT, "scheduled seek resume", |frame| {
            matches!(&frame.body, ServerMessage::Timeline(timeline)
            if timeline.base_pos_ms == SEEK && timeline.rate == Rate::NORMAL)
        })
        .await?;
    let ServerMessage::Timeline(timeline) = frame.body else {
        unreachable!("checked by predicate")
    };
    Ok(timeline)
}

async fn group_seek(
    host: &mut Peer,
    deputy: &mut Peer,
    client: &mut Program,
    guest: ClientId,
) -> Result<()> {
    host.send(intent(PlayAction::Seek { pos_ms: SEEK })).await?;
    let suspended = host
        .snapshot(IO_TIMEOUT, "suspended group seek", |snapshot| {
            snapshot.state == PlaybackState::Suspending
                && snapshot.timeline.rate == Rate::ZERO
                && snapshot.timeline.base_pos_ms == SEEK
        })
        .await?;
    client
        .line(IO_TIMEOUT, "client readiness at the seek target", |line| {
            line == "seek_ready_target_ms=90500 ready=true"
        })
        .await?;
    host.ready().await?;
    sleep(Duration::from_millis(200)).await;
    // A queue write followed by Resync identifies a snapshot taken after the
    // hold interval. Check both reliable streams for a premature resume.
    deputy.send(suggest("during-seek", 1)).await?;
    check_seek_held(deputy, suspended.timeline, guest).await?;
    check_seek_held(host, suspended.timeline, guest).await?;
    deputy.ready().await?;
    let (host_resume, deputy_resume) = tokio::try_join!(seek_resume(host), seek_resume(deputy))?;
    require(
        host_resume == deputy_resume
            && host_resume.base_host_time >= suspended.timeline.base_host_time
            && host_resume.rev > suspended.timeline.rev,
        "the peers did not receive one shared resume anchor",
    )?;
    client
        .line(IO_TIMEOUT, "resumed client playhead", |line| {
            playhead(line).is_some_and(|pos| pos >= SEEK)
        })
        .await?;
    Ok(())
}

async fn check_seek_held(peer: &mut Peer, suspended: Timeline, guest: ClientId) -> Result<()> {
    peer.resync().await?;
    let frame = peer
        .until(
            IO_TIMEOUT,
            "the held seek after the queue barrier",
            |frame| match &frame.body {
                ServerMessage::Timeline(timeline) => {
                    timeline.rev > suspended.rev && timeline.rate != Rate::ZERO
                }
                ServerMessage::Resync(resync) => resync
                    .snapshot
                    .queue
                    .iter()
                    .any(|entry| entry.content.id == "during-seek"),
                _ => false,
            },
        )
        .await?;
    require(
        matches!(frame.body, ServerMessage::Resync(resync) if resync.snapshot.state == PlaybackState::Suspending
            && resync.snapshot.timeline == suspended && ready(&resync.snapshot, HOST)
            && ready(&resync.snapshot, guest) && !ready(&resync.snapshot, DEPUTY)),
        "the seek did not stay suspended while the final peer was unready",
    )
}

async fn failover(host: Peer, deputy: &mut Peer, resumed: Timeline) -> Result<()> {
    host.probe(2).await?;
    let old_epoch = deputy.version.epoch;
    let cut_at = Instant::now();
    // A nonzero close simulates a lost host without volunteering a handoff.
    host.connection
        .close(7_u32.into(), b"conformance link lost");
    drop(host);
    let change = {
        let connection = deputy.connection.clone();
        let version = deputy.version;
        let mut probes = interval(Duration::from_secs(1));
        probes.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut seq = 1_u32;
        let waiting = deputy.until(Duration::from_secs(34), "host silence failover", |frame| {
            matches!(&frame.body, ServerMessage::HostChanged(_))
        });
        tokio::pin!(waiting);
        loop {
            tokio::select! {
                frame = &mut waiting => break frame?,
                _ = probes.tick() => {
                    let probe = Probe { seq, t0: u64::from(seq) };
                    connection.send_datagram(encode_probe_datagram(version.epoch, version.rev, probe)?.into())?;
                    seq = seq.wrapping_add(1);
                }
            }
        }
    };
    require(
        cut_at.elapsed() >= Duration::from_secs(29),
        "server transferred authority before host silence elapsed",
    )?;
    require(
        change.epoch == Epoch(old_epoch.0 + 1)
            && matches!(change.body, ServerMessage::HostChanged(host)
            if host.epoch == change.epoch && host.new_host == DEPUTY && host.reason == HostChangeReason::HostSilent),
        "host silence did not elect the buffered deputy at the next epoch",
    )?;
    // The new host's stale Pause must have no effect. A subsequent queue change
    // acts as a barrier on the same reliable stream before reading a snapshot.
    deputy.send_at(old_epoch, intent(PlayAction::Pause)).await?;
    deputy.send(suggest("after-failover", 1)).await?;
    deputy.resync().await?;
    let fenced = deputy
        .snapshot(IO_TIMEOUT, "post-failover snapshot", |snapshot| {
            snapshot
                .queue
                .iter()
                .any(|entry| entry.content.id == "after-failover")
        })
        .await?;
    require(
        fenced.host == Some(DEPUTY)
            && fenced.timeline == resumed
            && fenced.state == PlaybackState::Playing,
        "stale authority altered the running timeline",
    )
}

async fn playing_host(
    fixture: &Fixture,
    endpoint: &Endpoint,
    address: SocketAddr,
) -> Result<(Peer, Timeline)> {
    let (mut host, welcome) = Peer::join(
        endpoint,
        address,
        HOST,
        Version::default(),
        fixture.proof(None),
    )
    .await?;
    require(
        welcome.room.0 == ROOM && welcome.host == Some(HOST) && welcome.members.len() == 1,
        "initial Welcome did not establish a one-member room",
    )?;
    host.send(suggest(TRACK, 0)).await?;
    host.send(intent(PlayAction::Play)).await?;
    let frame = host.until(IO_TIMEOUT, "playing timeline", |frame| {
        matches!(&frame.body, ServerMessage::Timeline(timeline) if timeline.rate == Rate::NORMAL)
    }).await?;
    let ServerMessage::Timeline(timeline) = frame.body else {
        unreachable!("checked by predicate")
    };
    Ok((host, timeline))
}

async fn join_guest(
    fixture: &Fixture,
    client_bin: &Path,
    address: SocketAddr,
    host: &mut Peer,
    owner: ClientId,
) -> Result<(Program, ClientId, Snapshot)> {
    let mut client = Program::start(client_bin, &fixture.args("join", &address.to_string()))?;
    client
        .line(IO_TIMEOUT, "client join", |line| {
            line == "joined=conformance members=2 host=false"
        })
        .await?;
    let joined = host
        .snapshot(IO_TIMEOUT, "late join observed by the host", |snapshot| {
            snapshot.members.len() == 2
        })
        .await?;
    let guest = joined
        .members
        .iter()
        .find(|member| member.client_id != owner)
        .ok_or("the guest did not appear in the server snapshot")?
        .client_id;
    client
        .line(IO_TIMEOUT, "late-join playhead", |line| {
            playhead(line).is_some_and(|pos| pos.0 > 0)
        })
        .await?;
    Ok((client, guest, joined))
}

async fn join_and_seek(server_bin: &Path, client_bin: &Path) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let fixture = Fixture::new(directory.path())?;
    let (mut server, address) = fixture.server(server_bin, "127.0.0.1:0").await?;
    let cert = CertificateDer::from(std::fs::read(&fixture.certificate)?);
    let endpoint = client_endpoint((Ipv4Addr::LOCALHOST, 0).into(), cert)?;
    let (mut host, _) = playing_host(&fixture, &endpoint, address).await?;
    host.probe(1).await?;
    let (mut client, guest, _) = join_guest(&fixture, client_bin, address, &mut host, HOST).await?;
    let (mut deputy, welcome) = Peer::join(
        &endpoint,
        address,
        DEPUTY,
        Version::default(),
        fixture.proof(None),
    )
    .await?;
    require(
        welcome.members.len() == 3 && welcome.host == Some(HOST),
        "late Welcome has incorrect membership",
    )?;
    progress("join: full snapshots, datagram probe and late client playhead verified")?;
    group_seek(&mut host, &mut deputy, &mut client, guest).await?;
    progress("seek: playback stayed suspended until the final buffer was ready")?;
    server.terminate().await?;
    server.wait_success().await
}

async fn failover_and_restart(server_bin: &Path, client_bin: &Path) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let fixture = Fixture::new(directory.path())?;
    let (mut server, address) = fixture.server(server_bin, "127.0.0.1:0").await?;
    let cert = std::fs::read(&fixture.certificate)?;
    let endpoint = client_endpoint(
        (Ipv4Addr::LOCALHOST, 0).into(),
        CertificateDer::from(cert.clone()),
    )?;
    let (host, playing) = playing_host(&fixture, &endpoint, address).await?;
    let (mut deputy, _) = Peer::join(
        &endpoint,
        address,
        DEPUTY,
        Version::default(),
        fixture.proof(None),
    )
    .await?;
    deputy.ready().await?;
    deputy
        .snapshot(IO_TIMEOUT, "ready deputy", |snapshot| {
            ready(snapshot, DEPUTY)
        })
        .await?;
    failover(host, &mut deputy, playing).await?;
    progress(
        "failover: the ready deputy took over after host silence and rejected a stale intent",
    )?;
    let (mut client, guest, before_restart) =
        join_guest(&fixture, client_bin, address, &mut deputy, DEPUTY).await?;
    let before_line = client
        .line(IO_TIMEOUT, "playing position before restart", |line| {
            playhead(line).is_some_and(|pos| pos.0 >= 20_000)
        })
        .await?;
    let before_position = playhead(&before_line).ok_or("missing playhead before restart")?;
    let observed_at = Instant::now();

    server.terminate().await?;
    let restart = deputy
        .until(IO_TIMEOUT, "ServerRestarting", |frame| {
            matches!(frame.body, ServerMessage::ServerRestarting(_))
        })
        .await?;
    let ServerMessage::ServerRestarting(hint) = restart.body else {
        unreachable!("checked by predicate")
    };
    let retry_at = Instant::now() + Duration::from_millis(u64::from(hint.retry_after_ms));
    require(
        Duration::from_millis(u64::from(hint.retry_after_ms)) <= IO_TIMEOUT,
        "restart hint exceeded the reconvergence budget",
    )?;
    let close = timeout(IO_TIMEOUT, deputy.connection.closed()).await?;
    require(
        matches!(close, quinn::ConnectionError::ApplicationClosed(close) if close.error_code.into_inner() == u64::from(RESTART_CLOSE_CODE)),
        "the server did not close the connection with application code 1012",
    )?;
    server.wait_success().await?;
    let (mut replacement, reopened_at) = fixture.server(server_bin, &address.to_string()).await?;
    require(
        reopened_at == address && std::fs::read(&fixture.certificate)? == cert,
        "the restarted server changed its address or certificate",
    )?;
    sleep_until(retry_at).await;
    let (mut reconnected, restored) = Peer::join(
        &endpoint,
        address,
        DEPUTY,
        deputy.version,
        fixture.proof(Some(deputy.resume)),
    )
    .await?;
    require(
        reconnected.version.epoch == Epoch(restart.epoch.0 + 1)
            && reconnected.version.rev > restart.rev
            && restored.room == before_restart.room
            && restored.host == Some(DEPUTY)
            && restored.state == PlaybackState::Playing
            && restored.queue == before_restart.queue
            && restored.timeline.rate == Rate::NORMAL,
        "restart did not restore the room, authority, playback, queue and successor epoch",
    )?;
    let clock = reconnected.probe(1).await?;
    let restored_position = position_at(&restored.timeline, clock.t2);
    let elapsed_ms = u64::try_from(observed_at.elapsed().as_millis())?;
    let lower = before_position.0.saturating_sub(1_000);
    let upper = before_position
        .0
        .saturating_add(elapsed_ms)
        .saturating_add(1_000);
    require(
        (lower..=upper).contains(&restored_position.0),
        "restart lost the playing position after mapping the restored room clock",
    )?;
    client
        .line(IO_TIMEOUT, "rejoined client", |line| {
            line.starts_with("reconnected=conformance members=")
        })
        .await?;
    reconnected.resync().await?;
    reconnected
        .snapshot(IO_TIMEOUT, "restored member identities", |snapshot| {
            snapshot.members.len() == 2
                && [DEPUTY, guest].iter().all(|id| {
                    snapshot
                        .members
                        .iter()
                        .any(|member| member.client_id == *id)
                })
        })
        .await?;

    // A distinct transition proves the client is applying the new connection.
    reconnected
        .send(intent(PlayAction::Seek { pos_ms: SEEK }))
        .await?;
    reconnected
        .snapshot(IO_TIMEOUT, "post-restart seek", |snapshot| {
            snapshot.state == PlaybackState::Suspending && snapshot.timeline.base_pos_ms == SEEK
        })
        .await?;
    client
        .line(IO_TIMEOUT, "post-restart client readiness", |line| {
            line == "seek_ready_target_ms=90500 ready=true"
        })
        .await?;
    reconnected.ready().await?;
    seek_resume(&mut reconnected).await?;
    client
        .line(IO_TIMEOUT, "post-restart seek playhead", |line| {
            playhead(line).is_some_and(|pos| pos >= SEEK)
        })
        .await?;
    progress("restart: notice, close 1012, retained room and automatic client rejoin verified")?;
    replacement.terminate().await?;
    replacement.wait_success().await
}

pub(crate) async fn run(server_bin: &Path, client_bin: &Path) -> Result<()> {
    join_and_seek(server_bin, client_bin).await?;
    failover_and_restart(server_bin, client_bin).await
}
