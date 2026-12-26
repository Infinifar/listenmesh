//! Measure live QUIC and loopback WSS clients on one authenticated node.

mod web;

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead as _, BufWriter, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lmp_client::quic::{QuicClientError, QuicSession};
use lmp_client::session::Session;
use lmp_core::message::{
    ClientId, ClientMessage, Content, Intent, PlayAction, RoomId, Snapshot, Suggest, Timeline,
};
use lmp_core::time::{Epoch, Rate, Rev};
use lmp_quic::{MembershipSecret, client_endpoint, client_endpoint_with_udp_recv_buffer};
use quinn::{ConnectionError, Endpoint, TransportErrorCode, rustls::pki_types::CertificateDer};
use ring::digest::{SHA256, digest};
use tokio::sync::{Mutex, Semaphore, SemaphorePermit, mpsc, oneshot};
use tokio::task::{JoinError, JoinSet};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

use crate::scenario::{Result, progress, require};

const USAGE: &str = "Usage: lmp-conformance capacity ADDRESS TLS_NAME CERT_DER TOKEN ROOMS MEMBERS
    [--first-room N] [--total-rooms N] [--parallel-rooms N] [--parallel-joins N]
    [--loopback-sources N | --source-ip IP ...] [--udp-recv-buffer BYTES]
    [--rounds N] [--round-ms N] [--start-at UNIX_SECONDS | --wait-for-start RUN_ID]
    [--transport quic|wss|mixed] [--wss-address LOOPBACK:PORT --wss-cert-der CERT]
    [--samples CSV]";
const SAMPLE_COLUMNS: &str =
    "node,certificate_sha256,start_unix_ns,round_ms,members,room,round,latency_ns";
const TARGET: Duration = Duration::from_millis(50);
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(2);
const LIVENESS_TAIL: Duration = Duration::from_secs(5);
const MIN_ROOM_DISCONNECT_SLOT_MS: u64 = 20;
const SOURCE_BURST: usize = 32;
const SOURCE_INTERVAL: Duration = Duration::from_millis(125);
const MAX_ADMISSION_RETRIES: u32 = 6;
const MAX_CONNECTIONS: usize = 100_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    Quic,
    Wss,
    Mixed,
}

impl Transport {
    fn name(self) -> &'static str {
        match self {
            Self::Quic => "quic",
            Self::Wss => "wss",
            Self::Mixed => "mixed",
        }
    }

    fn web_count(self, members: usize) -> usize {
        match self {
            Self::Quic => 0,
            Self::Wss => members,
            Self::Mixed => members / 2,
        }
    }

    fn use_web(self, room: u64, member: usize) -> bool {
        match self {
            Self::Quic => false,
            Self::Wss => true,
            Self::Mixed => room.is_multiple_of(2) == member.is_multiple_of(2),
        }
    }

    fn check_connections(
        self,
        room: u64,
        members: usize,
        quic: usize,
        wss: usize,
        wss_host: bool,
    ) -> Result<()> {
        let expected_wss = self.web_count(members);
        let expected_quic = members - expected_wss;
        if quic != expected_quic || wss != expected_wss {
            return Err(format!(
                "room {room} connected {quic} QUIC and {wss} WSS members, expected {expected_quic} QUIC and {expected_wss} WSS"
            )
            .into());
        }
        // Check the global room number independently of the member assignment in use_web.
        if self == Self::Mixed && wss_host != room.is_multiple_of(2) {
            return Err(format!("room {room} has the wrong mixed-room host transport").into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Start {
    Automatic,
    At(u64),
    Coordinated(u64),
}

struct Config {
    address: SocketAddr,
    tls_name: String,
    transport: Transport,
    web: Option<(SocketAddr, PathBuf)>,
    certificate: PathBuf,
    token: PathBuf,
    rooms: u32,
    members: usize,
    first_room: u64,
    total_rooms: Option<u32>,
    parallel_rooms: usize,
    parallel_joins: usize,
    source_addresses: Vec<IpAddr>,
    udp_recv_buffer: Option<NonZeroUsize>,
    rounds: u32,
    round_ms: u32,
    start: Start,
    samples: Option<PathBuf>,
}

impl Config {
    fn parse(args: &[OsString]) -> Result<Self> {
        let [
            address,
            tls_name,
            certificate,
            token,
            rooms,
            members,
            options @ ..,
        ] = args
        else {
            return Err(USAGE.into());
        };
        let string = |arg: &OsStr| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or("expected UTF-8 argument")
        };
        let mut config = Self {
            address: string(address)?.parse()?,
            tls_name: string(tls_name)?,
            transport: Transport::Quic,
            web: None,
            certificate: certificate.into(),
            token: token.into(),
            rooms: string(rooms)?.parse()?,
            members: string(members)?.parse()?,
            first_room: 0,
            total_rooms: None,
            parallel_rooms: usize::MAX,
            parallel_joins: 48,
            source_addresses: Vec::new(),
            udp_recv_buffer: None,
            rounds: 3,
            round_ms: 10_000,
            start: Start::Automatic,
            samples: None,
        };
        let mut loopback_sources = None;
        let mut web_address: Option<SocketAddr> = None;
        let mut web_cert = None;
        let mut start_at = None;
        let mut wait_for_start = None;
        for option in options.chunks(2) {
            let [name, value] = option else {
                return Err(format!("missing value for {:?}", option[0]).into());
            };
            match name.to_str() {
                Some("--transport") => {
                    config.transport = match value.to_str() {
                        Some("quic") => Transport::Quic,
                        Some("wss") => Transport::Wss,
                        Some("mixed") => Transport::Mixed,
                        _ => return Err("expected quic, wss or mixed".into()),
                    }
                }
                Some("--wss-address") => web_address = Some(string(value)?.parse()?),
                Some("--wss-cert-der") => web_cert = Some(PathBuf::from(value)),
                Some("--first-room") => config.first_room = string(value)?.parse()?,
                Some("--total-rooms") => config.total_rooms = Some(string(value)?.parse()?),
                Some("--parallel-rooms") => config.parallel_rooms = string(value)?.parse()?,
                Some("--parallel-joins") => config.parallel_joins = string(value)?.parse()?,
                Some("--loopback-sources") => loopback_sources = Some(string(value)?.parse()?),
                Some("--source-ip") => config.source_addresses.push(string(value)?.parse()?),
                Some("--udp-recv-buffer") => config.udp_recv_buffer = Some(string(value)?.parse()?),
                Some("--rounds") => config.rounds = string(value)?.parse()?,
                Some("--round-ms") => config.round_ms = string(value)?.parse()?,
                Some("--start-at") => start_at = Some(string(value)?.parse()?),
                Some("--wait-for-start") => wait_for_start = Some(string(value)?.parse()?),
                Some("--samples") => config.samples = Some(value.into()),
                _ => return Err(format!("unknown option {name:?}\n{USAGE}").into()),
            }
        }
        config.start = match (start_at, wait_for_start) {
            (Some(_), Some(_)) => {
                return Err("cannot combine --start-at with --wait-for-start".into());
            }
            (Some(seconds), None) => Start::At(seconds),
            (None, Some(run_id)) => Start::Coordinated(run_id),
            (None, None) => Start::Automatic,
        };
        require(
            config.rooms > 0 && config.members > 0 && config.members <= Semaphore::MAX_PERMITS,
            "rooms and members must be positive and fit the runner's counters",
        )?;
        let end_room = config
            .first_room
            .checked_add(u64::from(config.rooms))
            .ok_or("room range overflows")?;
        if let Some(total) = config.total_rooms {
            require(
                !matches!(config.start, Start::Automatic),
                "--total-rooms requires --start-at or --wait-for-start",
            )?;
            require(
                end_room <= u64::from(total),
                "room range exceeds --total-rooms",
            )?;
        } else if matches!(config.start, Start::Coordinated(_)) {
            return Err("--wait-for-start requires --total-rooms".into());
        }
        let total = config.total_rooms.unwrap_or(config.rooms);
        // Other workers can have different occupancy. The coordinator checks
        // the whole plan. Even a standalone worker must never exceed the cap.
        let minimum = if config.transport == Transport::Mixed {
            2
        } else {
            1
        };
        let other = usize::try_from(total - config.rooms)?
            .checked_mul(minimum)
            .ok_or("member count overflows")?;
        require(
            config
                .members
                .checked_mul(usize::try_from(config.rooms)?)
                .and_then(|count| count.checked_add(other))
                .is_some_and(|count| count <= MAX_CONNECTIONS),
            "capacity limit is 100000 live connections",
        )?;
        require(
            config.parallel_joins > 0 && config.parallel_joins <= Semaphore::MAX_PERMITS,
            "invalid parallel join count",
        )?;
        require(
            config.parallel_rooms > 0,
            "--parallel-rooms must be positive",
        )?;
        require(
            config.rounds > 0 && config.round_ms > 0,
            "invalid intent schedule",
        )?;
        match (config.transport, web_address, web_cert) {
            (Transport::Quic, None, None) => {}
            (Transport::Quic, ..) => {
                return Err("WSS settings require --transport wss or mixed".into());
            }
            (_, Some(address), Some(certificate)) => {
                require(
                    config.tls_name == web::TLS_NAME
                        && address.is_ipv4()
                        && address.ip().is_loopback()
                        && address.port() != 0
                        && config.address.ip() == address.ip()
                        && config.address.port() != 0,
                    "WSS requires the local test TLS identity and the same IPv4 loopback host",
                )?;
                require(
                    config.transport != Transport::Mixed || config.members.is_multiple_of(2),
                    "mixed rooms require an even number of members",
                )?;
                if loopback_sources.is_none() && config.source_addresses.is_empty() {
                    config.source_addresses.push(Ipv4Addr::LOCALHOST.into());
                }
                config.web = Some((address, certificate));
            }
            _ => return Err("missing --wss-address or --wss-cert-der".into()),
        }
        config.source_addresses =
            source_addresses(config.address, loopback_sources, config.source_addresses)?;
        require(
            config.web.is_none() || config.source_addresses.iter().all(IpAddr::is_loopback),
            "capacity WebSockets require loopback sources",
        )?;
        Ok(config)
    }
}

fn source_addresses(
    destination: SocketAddr,
    loopback_sources: Option<u8>,
    addresses: Vec<IpAddr>,
) -> Result<Vec<IpAddr>> {
    require(
        loopback_sources.is_none() || addresses.is_empty(),
        "cannot combine --source-ip and --loopback-sources",
    )?;
    let loopback_sources = loopback_sources.unwrap_or(0);
    if loopback_sources > 0 {
        require(
            loopback_sources < u8::MAX
                && matches!(destination.ip(), IpAddr::V4(ip) if ip.is_loopback()),
            "--loopback-sources requires an IPv4 loopback destination and at most 254 sources",
        )?;
        return Ok((1..=loopback_sources)
            .map(|index| Ipv4Addr::new(127, 0, 0, index).into())
            .collect());
    }
    if addresses.is_empty() {
        let wildcard = if destination.is_ipv4() {
            Ipv4Addr::UNSPECIFIED.into()
        } else {
            Ipv6Addr::UNSPECIFIED.into()
        };
        return Ok(vec![wildcard]);
    }
    let destination_ip = destination.ip();
    require(
        destination_ip == destination_ip.to_canonical()
            && addresses.iter().all(|&ip| {
                ip.is_ipv4() == destination.is_ipv4()
                    && ip == ip.to_canonical()
                    && !ip.is_unspecified()
                    && !ip.is_multicast()
                    && ip != IpAddr::V4(Ipv4Addr::BROADCAST)
            }),
        "--source-ip requires a concrete unicast IP in the destination's native address family",
    )?;
    require(
        addresses.iter().collect::<BTreeSet<_>>().len() == addresses.len(),
        "--source-ip addresses must be unique",
    )?;
    Ok(addresses)
}

pub(crate) fn run(args: &[OsString]) -> Result<()> {
    if let [help] = args
        && (help == "--help" || help == "-h")
    {
        return progress(USAGE);
    }
    let config = Config::parse(args)?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(measure(config))
}

struct Source {
    address: IpAddr,
    endpoint: Option<Endpoint>,
    next_room: Mutex<Instant>,
}

impl Source {
    async fn room_open_slot<'a>(&self, joins: &'a Semaphore) -> Result<SemaphorePermit<'a>> {
        let mut next = self.next_room.lock().await;
        sleep_until(*next).await;
        let slot = joins.acquire().await?;
        *next = Instant::now() + SOURCE_INTERVAL;
        Ok(slot)
    }
}

struct Load {
    config: Config,
    namespace: u64,
    fingerprint: String,
    sources: Vec<Source>,
    web: Option<web::Endpoint>,
    token: MembershipSecret,
    joins: Semaphore,
    admission_retries: AtomicUsize,
}

fn fingerprint(certificate: &[u8]) -> String {
    digest(&SHA256, certificate)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Load {
    fn new(config: Config) -> Result<Self> {
        let certificate = CertificateDer::from(std::fs::read(&config.certificate)?);
        let fingerprint = fingerprint(certificate.as_ref());
        let web = match &config.web {
            Some((address, path)) => Some(web::Endpoint::new(*address, std::fs::read(path)?)?),
            None => None,
        };
        let namespace = match config.start {
            Start::At(namespace) | Start::Coordinated(namespace) => namespace,
            Start::Automatic => {
                let mut bytes = [0; 8];
                getrandom::fill(&mut bytes)?;
                u64::from_le_bytes(bytes)
            }
        };
        let token: [u8; 32] = std::fs::read(&config.token)?
            .try_into()
            .map_err(|_| "join token file must contain exactly 32 bytes")?;
        let mut effective_buffer = usize::MAX;
        let sources: Vec<_> = config
            .source_addresses
            .iter()
            .copied()
            .map(|ip| -> Result<_> {
                if config.transport == Transport::Wss {
                    return Ok(Source {
                        address: ip,
                        endpoint: None,
                        next_room: Mutex::new(Instant::now()),
                    });
                }
                let bind = SocketAddr::new(ip, 0);
                let endpoint = match config.udp_recv_buffer {
                    Some(requested) => {
                        client_endpoint_with_udp_recv_buffer(bind, certificate.clone(), requested)
                            .map(|(endpoint, size)| {
                                effective_buffer = effective_buffer.min(size);
                                endpoint
                            })
                    }
                    None => client_endpoint(bind, certificate.clone()),
                }
                .map_err(|error| format!("could not bind source {ip}: {error}"))?;
                Ok(Source {
                    address: ip,
                    endpoint: Some(endpoint),
                    next_room: Mutex::new(Instant::now()),
                })
            })
            .collect::<Result<_>>()?;
        if config.udp_recv_buffer.is_some() && config.transport != Transport::Wss {
            progress(&format!(
                "udp_recv_buffer_bytes={effective_buffer} udp_recv_sockets={}",
                sources.len()
            ))?;
        }
        Ok(Self {
            joins: Semaphore::new(config.parallel_joins),
            config,
            namespace,
            fingerprint,
            sources,
            web,
            token: MembershipSecret::new(token),
            admission_retries: AtomicUsize::new(0),
        })
    }

    async fn connect(
        &self,
        index: usize,
        member: usize,
        room: &RoomId,
        id: ClientId,
    ) -> Result<Peer> {
        let number = self.config.first_room + u64::try_from(index)?;
        let use_web = self.config.transport.use_web(number, member);
        let sources = self.sources.len();
        // In mixed rooms give each QUIC/WSS pair the same source. Otherwise
        // parity would confine all WSS users to half the addresses.
        let slot = if self.config.transport == Transport::Mixed {
            member / 2
        } else {
            member
        };
        let source = &self.sources[(index % sources + slot % sources) % sources];
        let pace_room_open =
            member == 0 && usize::try_from(self.config.rooms)? > sources * SOURCE_BURST;
        if member >= sources * SOURCE_BURST {
            sleep(SOURCE_INTERVAL).await;
        }
        let mut retry = 0;
        loop {
            let result = {
                let _slot = if pace_room_open {
                    source.room_open_slot(&self.joins).await?
                } else {
                    self.joins.acquire().await?
                };
                if use_web {
                    let endpoint = self.web.as_ref().ok_or("missing capacity WSS listener")?;
                    timeout(
                        Duration::from_secs(5),
                        endpoint.join(source.address, room, id, self.token),
                    )
                    .await??
                    .map(|peer| Peer::Web(Box::new(peer)))
                } else {
                    match QuicSession::connect_session_with_token(
                        source
                            .endpoint
                            .as_ref()
                            .ok_or("missing capacity QUIC endpoint")?,
                        self.config.address,
                        &self.config.tls_name,
                        Session::new(room.clone(), id),
                        Some(self.token),
                    )
                    .await
                    {
                        Ok(session) => Some(Peer::Quic(Box::new(session))),
                        Err(QuicClientError::AdmissionRateLimited) => None,
                        Err(QuicClientError::Connection(ConnectionError::ConnectionClosed(
                            close,
                        ))) if close.error_code == TransportErrorCode::CONNECTION_REFUSED => None,
                        Err(error) => return Err(error.into()),
                    }
                }
            };
            if let Some(session) = result {
                return Ok(session);
            }
            require(
                retry < MAX_ADMISSION_RETRIES,
                "capacity admission rate limited",
            )?;
            retry += 1;
            self.admission_retries.fetch_add(1, Ordering::Relaxed);
            sleep(SOURCE_INTERVAL * retry).await;
        }
    }
}

enum Peer {
    Quic(Box<QuicSession>),
    Web(Box<web::Peer>),
}

impl Peer {
    fn version(&self) -> Option<(Epoch, Rev)> {
        match self {
            Self::Quic(peer) => peer.version(),
            Self::Web(peer) => peer.session.session().version(),
        }
    }

    fn snapshot(&self) -> Option<&Snapshot> {
        match self {
            Self::Quic(peer) => peer.snapshot(),
            Self::Web(peer) => peer.session.session().snapshot(),
        }
    }

    async fn send(&mut self, message: ClientMessage) -> Result<()> {
        match self {
            Self::Quic(peer) => Ok(peer.send(message).await?),
            Self::Web(peer) => peer.send(message).await,
        }
    }

    async fn drive(&mut self) -> Result<()> {
        match self {
            Self::Quic(peer) => Ok(peer.drive().await?),
            Self::Web(peer) => peer.drive().await,
        }
    }
}

struct Receipt {
    member: usize,
    timeline: Timeline,
    applied: Instant,
}

async fn drive_member(
    mut session: Peer,
    member: usize,
    mut commands: Option<mpsc::Receiver<PlayAction>>,
    receipts: mpsc::Sender<Receipt>,
) -> Result<()> {
    let (epoch, _) = session.version().ok_or("member has no applied version")?;
    let mut observed = session
        .snapshot()
        .ok_or("member has no snapshot")?
        .timeline
        .rev;
    loop {
        if let Some(commands) = &mut commands {
            tokio::select! {
                result = session.drive() => result?,
                action = commands.recv() => {
                    let action = action.ok_or("room stopped sending intents")?;
                    session.send(ClientMessage::Intent(Intent { action, at_host_time: None })).await?;
                }
            }
        } else {
            session.drive().await?;
        }
        require(
            session.version().is_some_and(|(seen, _)| seen == epoch),
            "room epoch changed",
        )?;
        let timeline = session
            .snapshot()
            .ok_or("member lost the room snapshot")?
            .timeline;
        if timeline.rev > observed {
            observed = timeline.rev;
            receipts
                .send(Receipt {
                    member,
                    timeline,
                    applied: Instant::now(),
                })
                .await?;
        }
    }
}

fn peer_stopped(
    result: Option<std::result::Result<Result<()>, JoinError>>,
) -> Box<dyn std::error::Error + Send + Sync> {
    match result {
        Some(Ok(Err(error))) => error,
        Some(Err(error)) => error.into(),
        _ => "member driver stopped".into(),
    }
}

struct Room {
    number: u64,
    members: usize,
    wss_members: usize,
    rev: Rev,
    commands: mpsc::Sender<PlayAction>,
    receipts: mpsc::Receiver<Receipt>,
    peers: JoinSet<Result<()>>,
}

fn client_id(room: u64, member: usize) -> Result<ClientId> {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&room.to_be_bytes());
    bytes[8..].copy_from_slice(&u64::try_from(member)?.to_be_bytes());
    Ok(ClientId(bytes))
}

async fn prepare_track(session: &mut Peer) -> Result<()> {
    timeout(Duration::from_secs(5), async {
        session
            .send(ClientMessage::Suggest(Suggest {
                track: Content {
                    provider: "local".into(),
                    id: "capacity-fixture".into(),
                    duration_hint: None,
                    fingerprint: None,
                },
                client_seq: 0,
            }))
            .await?;
        while session
            .snapshot()
            .is_some_and(|snapshot| snapshot.queue.is_empty())
        {
            session.drive().await?;
        }
        Result::Ok(())
    })
    .await??;
    Ok(())
}

impl Room {
    async fn open(load: &Load, index: u32) -> Result<Self> {
        let number = load.config.first_room + u64::from(index);
        let id = RoomId(format!("capacity-{:016x}-{number}", load.namespace));
        let count = load.config.members;
        let host_id = client_id(number, 0)?;
        let (commands, host_commands) = mpsc::channel(1);
        let mut host_commands = Some(host_commands);
        let (updates, receipts) = mpsc::channel(count);
        let mut peers = JoinSet::new();
        let mut rev = Rev(0);
        let mut quic = 0;
        let mut wss = 0;
        let mut wss_host = false;
        for member in 0..count {
            let connect = load.connect(
                usize::try_from(index)?,
                member,
                &id,
                client_id(number, member)?,
            );
            let mut session = tokio::select! {
                biased;
                stopped = peers.join_next(), if !peers.is_empty() => Err(peer_stopped(stopped)),
                joined = connect => joined,
            }
            .map_err(|error| format!("room {number} admitting member {member}: {error}"))?;
            let snapshot = session.snapshot().ok_or("missing Welcome snapshot")?;
            if snapshot.members.len() != member + 1 || snapshot.host != Some(host_id) {
                return Err(format!(
                    "room {number} admitting member {member}: Welcome reports {} of {} members and expected host present={}",
                    snapshot.members.len(), member + 1, snapshot.host == Some(host_id),
                ).into());
            }
            match &session {
                Peer::Quic(_) => quic += 1,
                Peer::Web(_) => wss += 1,
            }
            if member == 0 {
                wss_host = matches!(session, Peer::Web(_));
                require(
                    snapshot.queue.is_empty(),
                    "benchmark room already contains a track",
                )?;
                prepare_track(&mut session).await?;
            }
            rev = session.version().ok_or("missing Welcome version")?.1;
            let member_commands = host_commands.take();
            let updates = updates.clone();
            peers.spawn(async move {
                drive_member(session, member, member_commands, updates)
                    .await
                    .map_err(|error| format!("member {member}: {error}").into())
            });
        }
        load.config
            .transport
            .check_connections(number, count, quic, wss, wss_host)?;
        Ok(Self {
            number,
            members: quic + wss,
            wss_members: wss,
            rev,
            commands,
            receipts,
            peers,
        })
    }

    async fn stay_connected(&mut self, until: Instant) -> Result<()> {
        tokio::select! {
            biased;
            stopped = self.peers.join_next() => Err(peer_stopped(stopped)),
            () = sleep_until(until) => Ok(()),
        }
    }

    async fn measure_intent(
        &mut self,
        round: u32,
        issued_at: Instant,
        seen: &mut [bool],
    ) -> Result<Duration> {
        let (action, rate) = if round.is_multiple_of(2) {
            (PlayAction::Play, Rate::NORMAL)
        } else {
            (PlayAction::Pause, Rate::ZERO)
        };
        self.rev = Rev(self.rev.0.checked_add(1).ok_or("room revision exhausted")?);
        seen.fill(false);
        self.commands.send(action).await?;
        let mut last = issued_at;
        let mut first_timeline = None;
        for _ in 0..self.members {
            let receipt = tokio::select! {
                stopped = self.peers.join_next() => return Err(peer_stopped(stopped)),
                receipt = self.receipts.recv() => receipt.ok_or("member receipts ended")?,
            };
            require(
                receipt.timeline.rev == self.rev
                    && receipt.timeline.rate == rate
                    && first_timeline.is_none_or(|first| first == receipt.timeline)
                    && receipt.applied >= issued_at
                    && !seen[receipt.member],
                "received an unexpected or duplicate timeline observation",
            )?;
            first_timeline = Some(receipt.timeline);
            seen[receipt.member] = true;
            last = last.max(receipt.applied);
        }
        Ok(last - issued_at)
    }

    async fn measure(mut self, schedule: Schedule) -> Result<(u64, usize, Vec<Duration>)> {
        let interval = Duration::from_millis(u64::from(schedule.round_ms));
        let mut seen = vec![false; self.members];
        let mut samples = Vec::with_capacity(usize::try_from(schedule.rounds)?);
        for round in 0..schedule.rounds {
            let issued_at = schedule.start + schedule.issue_offset(self.number, round);
            self.stay_connected(issued_at).await?;
            let deadline = issued_at + interval.min(SAMPLE_TIMEOUT);
            match timeout_at(deadline, self.measure_intent(round, issued_at, &mut seen)).await {
                Ok(sample) => samples.push(sample?),
                Err(_) => {
                    let applied = seen.iter().filter(|&&received| received).count();
                    return Err(format!(
                        "room {} intent {round} timed out after {applied}/{} member observations",
                        self.number, self.members
                    )
                    .into());
                }
            }
        }
        self.stay_connected(schedule.disconnect_at(self.number)?)
            .await?;
        Ok((self.number, self.wss_members, samples))
    }
}

#[derive(Clone, Copy)]
struct Schedule {
    start: Instant,
    liveness_end: Instant,
    start_unix_ns: u128,
    first_room: u64,
    rooms: u32,
    rounds: u32,
    round_ms: u32,
}

impl Schedule {
    fn new(config: &Config, start_at: Option<u64>) -> Result<Self> {
        let (monotonic, wall_clock) = (0..5)
            .find_map(|_| {
                let before = Instant::now();
                let wall = SystemTime::now();
                let elapsed = before.elapsed();
                (elapsed < Duration::from_millis(1)).then_some((before + elapsed / 2, wall))
            })
            .ok_or("could not align the wall and monotonic clocks within 1 ms")?;
        let wall_start = match start_at {
            Some(seconds) => UNIX_EPOCH
                .checked_add(Duration::from_secs(seconds))
                .ok_or("invalid start time")?,
            None => wall_clock + Duration::from_secs(1),
        };
        let wait = wall_start
            .duration_since(wall_clock)
            .map_err(|_| "scheduled measurement start has already passed")?;
        let start = monotonic
            .checked_add(wait)
            .ok_or("start time is out of range")?;
        let width = Duration::from_millis(u64::from(config.round_ms) * u64::from(config.rounds));
        let liveness_end = start
            .checked_add(width + SAMPLE_TIMEOUT + LIVENESS_TAIL)
            .ok_or("measurement window is out of range")?;
        Ok(Self {
            start,
            liveness_end,
            start_unix_ns: wall_start.duration_since(UNIX_EPOCH)?.as_nanos(),
            first_room: config.total_rooms.map_or(config.first_room, |_| 0),
            rooms: config.total_rooms.unwrap_or(config.rooms),
            rounds: config.rounds,
            round_ms: config.round_ms,
        })
    }

    fn issue_offset(self, room: u64, round: u32) -> Duration {
        let index = room - self.first_room;
        let interval = u64::from(self.round_ms);
        let slot = interval * index / u64::from(self.rooms);
        Duration::from_millis(interval * u64::from(round) + slot)
    }

    fn disconnect_at(self, room: u64) -> Result<Instant> {
        // Preserve slow schedules and keep dense room ranges from closing in a burst.
        let paced = Duration::from_millis((room - self.first_room) * MIN_ROOM_DISCONNECT_SLOT_MS);
        let offset = self.issue_offset(room, 0).max(paced);
        self.liveness_end
            .checked_add(offset)
            .ok_or_else(|| "disconnect time is out of range".into())
    }
}

fn write_samples(
    path: &Path,
    load: &Load,
    schedule: Schedule,
    samples: &[(u64, usize, Vec<Duration>)],
) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    let mut file = BufWriter::new(staged.as_file_mut());
    let total_rooms = load.config.total_rooms;
    let run_id = match load.config.start {
        Start::Coordinated(run_id) => Some(run_id),
        _ => None,
    };
    write!(file, "{SAMPLE_COLUMNS}")?;
    if total_rooms.is_some() {
        write!(file, ",total_rooms,scheduled_unix_ns")?;
    }
    if run_id.is_some() {
        write!(file, ",run_id")?;
    }
    if load.web.is_some() {
        write!(
            file,
            ",transport,wss_node,wss_certificate_sha256,wss_members"
        )?;
    }
    writeln!(file)?;
    let metadata = format!(
        "{},{},{},{},{}",
        load.config.address,
        load.fingerprint,
        schedule.start_unix_ns,
        schedule.round_ms,
        load.config.members
    );
    for (room, wss_members, times) in samples {
        for (round, sample) in times.iter().enumerate() {
            write!(file, "{metadata},{room},{round},{}", sample.as_nanos())?;
            if let Some(total) = total_rooms {
                let round = u32::try_from(round)?;
                let scheduled =
                    schedule.start_unix_ns + schedule.issue_offset(*room, round).as_nanos();
                write!(file, ",{total},{scheduled}")?;
            }
            if let Some(run_id) = run_id {
                write!(file, ",{run_id}")?;
            }
            if let Some(web) = &load.web {
                write!(
                    file,
                    ",{},{},{},{wss_members}",
                    load.config.transport.name(),
                    web.address,
                    web.fingerprint
                )?;
            }
            writeln!(file)?;
        }
    }
    file.flush()?;
    drop(file);
    staged.persist(path)?;
    Ok(())
}

fn check_ready(rooms: &mut [Room]) -> Result<()> {
    for room in rooms {
        if let Some(stopped) = room.peers.try_join_next() {
            return Err(format!(
                "room {} lost a member before measurement: {}",
                room.number,
                peer_stopped(Some(stopped)),
            )
            .into());
        }
    }
    Ok(())
}

async fn wait_for_start(rooms: &mut [Room]) -> Result<u64> {
    let (send, mut start) = oneshot::channel();
    // A detached reader lets the generator exit with an open stdin if a member leaves.
    std::thread::Builder::new().spawn(move || {
        let _ = send.send(read_start_signal());
    })?;
    loop {
        check_ready(rooms)?;
        tokio::select! {
            result = &mut start => return result?,
            () = sleep(Duration::from_millis(100)) => {}
        }
    }
}

fn read_start_signal() -> Result<u64> {
    let mut line = String::new();
    io::stdin().lock().take(64).read_line(&mut line)?;
    let seconds = line
        .strip_suffix('\n')
        .ok_or("expected a newline-terminated measurement start on stdin")?;
    seconds
        .trim()
        .parse()
        .map_err(|_| "expected a Unix second on stdin".into())
}

async fn measure(config: Config) -> Result<()> {
    let load = Arc::new(Load::new(config)?);
    let started = Instant::now();
    let rooms = usize::try_from(load.config.rooms)?;
    let mut joining = JoinSet::new();
    let mut pending = 0..load.config.rooms;
    let open_room = |index| {
        let load = Arc::clone(&load);
        async move { Room::open(&load, index).await }
    };
    for index in pending.by_ref().take(load.config.parallel_rooms) {
        joining.spawn(open_room(index));
    }
    let parallel_rooms = joining.len();
    let mut ready = Vec::with_capacity(rooms);
    while let Some(joined) = joining.join_next().await {
        ready.push(joined??);
        if ready.len().is_multiple_of(100) {
            progress(&format!("filled_rooms={}/{rooms}", ready.len()))?;
        }
        if let Some(index) = pending.next() {
            joining.spawn(open_room(index));
        }
    }
    check_ready(&mut ready)?;
    let members = load.config.members;
    let connected = ready.iter().map(|room| room.members).sum::<usize>();
    require(
        connected == rooms.checked_mul(members).ok_or("member count overflows")?,
        "connected member count differs from the capacity plan",
    )?;
    let load_report = format!(
        "rooms={rooms} members_per_room={members} connected={connected} join_seconds={:.3} admission_retries={} parallel_rooms={parallel_rooms} transport={} wss_connected={}",
        started.elapsed().as_secs_f64(),
        load.admission_retries.load(Ordering::Relaxed),
        load.config.transport.name(),
        ready.iter().map(|room| room.wss_members).sum::<usize>(),
    );
    let start_at = match load.config.start {
        Start::Automatic => None,
        Start::At(seconds) => Some(seconds),
        Start::Coordinated(run_id) => {
            progress(&format!("ready {load_report} run_id={run_id}"))?;
            io::stdout().lock().flush()?;
            Some(wait_for_start(&mut ready).await?)
        }
    };
    let schedule = Schedule::new(&load.config, start_at)?;
    progress(&format!(
        "loaded {load_report} start_unix_ns={}",
        schedule.start_unix_ns
    ))?;
    let mut measuring = JoinSet::new();
    for room in ready {
        measuring.spawn(room.measure(schedule));
    }
    let mut samples = Vec::with_capacity(rooms);
    while let Some(sample) = measuring.join_next().await {
        samples.push(sample??);
    }
    if let Some(path) = &load.config.samples {
        write_samples(path, &load, schedule, &samples)?;
    }
    let mut ordered: Vec<_> = samples
        .into_iter()
        .flat_map(|(_, _, times)| times)
        .collect();
    ordered.sort_unstable();
    let intents = ordered.len();
    let max = ordered.last().ok_or("no intent samples")?;
    let p99 = ordered[intents - intents / 100 - 1];
    progress(&format!(
        "measured intents={intents} receipts={} p99_ms={:.3} max_ms={:.3} p99_below_50_ms={}",
        intents
            .checked_mul(members)
            .ok_or("receipt count overflows")?,
        p99.as_secs_f64() * 1_000.0,
        max.as_secs_f64() * 1_000.0,
        p99 < TARGET,
    ))?;
    require(p99 < TARGET, "measured P99 is at least 50 ms")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: &str = "127.0.0.1:7443 capacity.listenmesh.test node.der token";
    const WSS: &str = "--wss-address 127.0.0.1:9443 --wss-cert-der wss.der";

    fn parse(args: &str) -> Result<Config> {
        Config::parse(
            &args
                .split_whitespace()
                .map(OsString::from)
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn default_quic_and_local_wss_sources() -> Result<()> {
        let normal = parse(&format!("{LOCAL} 1 3"))?;
        assert!(normal.transport == Transport::Quic && normal.web.is_none());
        let web = parse(&format!(
            "{LOCAL} 1 3 --transport wss {WSS} --loopback-sources 4"
        ))?;
        assert!(web.transport == Transport::Wss && web.web.is_some());
        assert_eq!(web.source_addresses.len(), 4);
        assert!(web.source_addresses.iter().all(IpAddr::is_loopback));
        let default = parse(&format!("{LOCAL} 1 1 --transport wss {WSS}"))?;
        assert_eq!(default.source_addresses, [IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        Ok(())
    }

    #[test]
    fn only_test_wss_endpoints_and_loopback_sources_are_allowed() {
        let good = format!("{LOCAL} 1 2 --transport wss {WSS}");
        for invalid in [
            good.replace("capacity.listenmesh.test", "other.test"),
            good.replace("127.0.0.1", "192.0.2.1"),
            good.replace("127.0.0.1:9443", "127.0.0.2:9443"),
            good.replace(":9443", ":0"),
            good.replace(" --wss-cert-der wss.der", ""),
            good.replace(" --wss-address 127.0.0.1:9443", ""),
            good.replace(" --transport wss", ""),
            format!("{good} --source-ip 192.0.2.1"),
        ] {
            assert!(parse(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn mixed_rooms_split_evenly_and_alternate_hosts() -> Result<()> {
        assert!(parse(&format!("{LOCAL} 2 3 --transport mixed {WSS}")).is_err());
        let config = parse(&format!("{LOCAL} 2 200 --transport mixed {WSS}"))?;
        let mode = config.transport;
        for room in 5..=6 {
            let web = (0..config.members)
                .filter(|&member| mode.use_web(room, member))
                .count();
            assert_eq!(web, 100);
            assert_eq!(mode.web_count(config.members), web);
        }
        assert!(!mode.use_web(5, 0));
        assert!(mode.use_web(6, 0));
        Ok(())
    }

    #[test]
    fn reject_wrong_peer_counts_and_swapped_mixed_hosts() -> Result<()> {
        let mixed = Transport::Mixed;
        mixed.check_connections(5, 4, 2, 2, false)?;
        mixed.check_connections(6, 4, 2, 2, true)?;
        assert!(mixed.check_connections(5, 4, 2, 2, true).is_err());
        assert!(mixed.check_connections(6, 4, 2, 2, false).is_err());
        assert!(mixed.check_connections(5, 4, 3, 1, false).is_err());
        assert!(mixed.check_connections(5, 4, 1, 2, false).is_err());
        assert!(mixed.check_connections(6, 4, 2, 1, true).is_err());
        assert!(
            Transport::Quic
                .check_connections(5, 4, 3, 1, false)
                .is_err()
        );
        assert!(Transport::Wss.check_connections(6, 4, 1, 3, true).is_err());
        Ok(())
    }

    #[test]
    fn live_limit_precedes_file_access_and_includes_other_rooms() {
        for options in [
            String::new(),
            format!("--transport mixed {WSS}"),
            format!("--transport wss {WSS}"),
        ] {
            assert!(parse(&format!("{LOCAL} 500 200 {options}")).is_ok());
            assert!(parse(&format!("{LOCAL} 501 200 {options}")).is_err());
            assert!(
                parse(&format!(
                    "{LOCAL} 500 200 {options} --total-rooms 501 --wait-for-start 1"
                ))
                .is_err()
            );
        }
    }
}
