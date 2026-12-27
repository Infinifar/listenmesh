//! A single-room QUIC server and client for the LAN audio demo.

#![forbid(unsafe_code)]

use std::error::Error;
use std::io::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::{NonZeroU8, NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::time::Duration;

use lmp_client::quic::{QuicClientError, QuicSession};
use lmp_client::session::{Session, SessionDiagnostics};
use lmp_core::message::{
    ClientId, ClientMessage, Content, Intent, PlayAction, PlaybackState, RoomId, SetReady, Suggest,
};
use lmp_core::time::PosMs;
use lmp_quic::{FrameError, MembershipSecret};
use lmp_server::drift::{ABS_DRIFT_METRIC, DRIFT_METRIC};
use lmp_server::quic::{serve, serve_persistent_with_policy};
use lmp_server::room::RoomConfig;
use lmp_server::storage::{RoomStore, ServerIdentity, WriteBehindConfig};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
use metrics_util::MetricKindMask;
use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until};

mod audio;
mod browser;
mod cluster;
mod media;

use audio::{Audio, AudioReport};
use media::Pcm;

type AppResult<T = ()> = Result<T, Box<dyn Error>>;

const USAGE: &str = "Usage:
  lmp serve <bind-addr> <room> <tls-name> <certificate.der> [--metrics-addr <addr>]
            [--join-token-file <path>] [--state-dir <directory>]
            [--checkpoint-revs <count>] [--checkpoint-ms <milliseconds>]
  lmp serve-node <bind-addr> <catalog-dir> <node> <tls-name> <certificate.der>
                 [--metrics-addr <addr>] [--max-rooms <count>]
                 [--join-token-file <path> | [--require-room-tokens] --room-token-file <room> <path> ...]
                 [--udp-recv-buffer <bytes>] [--udp-recv-sockets <count>]
                 [--wss-bind <addr> ... --wss-origin <origin> --wss-cert <chain.pem> --wss-key <key.pem>]
                 [--checkpoint-revs <count>] [--checkpoint-ms <milliseconds>]
  lmp rebalance <catalog-dir> <nodes-file>
  lmp route <routing-file> <room>
  lmp serve-web <bind-addr> <room> <origin> <certificate.pem> <key.pem>
                --state-dir <directory> [--ws-only] [--join-token-file <path>]
                [--checkpoint-revs <count>] [--checkpoint-ms <milliseconds>]
  lmp join <server-addr> <room> <tls-name> <certificate.der>
           [--join-token-file <path>] [--reclaim-host]
           [--audio <path>] [--output-device <host:device>]
           [--output-offset-ms <signed-ms>] [--output-buffer-ms <ms>]
           [--track <local-id>] [--seek-after <seconds> <position-ms>]
           [--pause-after <seconds>] [--resume-after <seconds>] [--seconds <seconds>]
  lmp join-cluster <routing-file> <room> <tls-name> <certificate-dir> [join options]

The first client becomes host. --track starts a local track in an empty queue.
--audio plays a matching local PCM WAV, FLAC or MP3 file.
--wav is an alias for --audio.
--output-device selects a specific CPAL output device.
--output-offset-ms adds a measured residual delay to the device prediction.
--output-buffer-ms requests an audio callback buffer duration.
A join token file contains exactly 32 raw bytes.
Repeat --room-token-file once per room to set distinct join tokens on a node.
--require-room-tokens refuses to start a node without an explicit room list.
--state-dir persists the room and TLS identity across server restarts.
--checkpoint-revs bounds crash loss in revisions (default 16).
--checkpoint-ms sets the write-behind interval (default 1000).
--reclaim-host asks for former host authority after reconnecting.
Timing options are measured from the start of this client's room session.
";

struct ConnectionArgs {
    addr: SocketAddr,
    room: RoomId,
    tls_name: String,
    certificate: PathBuf,
}

struct ClientArgs {
    target: ClientTarget,
    room: RoomId,
    tls_name: String,
}

enum ClientTarget {
    Direct(SocketAddr, PathBuf),
    Routed {
        routing: PathBuf,
        certificates: PathBuf,
    },
}

struct ActiveTarget {
    endpoint: quinn::Endpoint,
    remote: SocketAddr,
}

impl ClientTarget {
    async fn resolve(&self, room: &RoomId) -> AppResult<ActiveTarget> {
        let (remote, certificate) = match self {
            Self::Direct(address, path) => (*address, path.clone()),
            Self::Routed {
                routing,
                certificates,
            } => {
                let topology = cluster::read_topology(routing).await?;
                let (node, address) = topology.owner(room);
                (address, certificates.join(format!("{node}.der")))
            }
        };
        let certificate = CertificateDer::from(tokio::fs::read(certificate).await?);
        let bind = if remote.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        let endpoint = lmp_quic::client_endpoint(SocketAddr::new(bind, 0), certificate)?;
        Ok(ActiveTarget { endpoint, remote })
    }
}

#[derive(PartialEq, Eq)]
enum ServerMode {
    NativeRoom,
    WebRoom,
    Node,
}

struct WssOptions {
    addresses: Vec<SocketAddr>,
    origin: String,
    certificate: PathBuf,
    key: PathBuf,
}

#[derive(Default)]
struct ServerOptions {
    metrics_addr: Option<SocketAddr>,
    join_token_file: Option<PathBuf>,
    room_token_files: std::collections::HashMap<RoomId, PathBuf>,
    state_dir: Option<PathBuf>,
    max_rooms: Option<usize>,
    udp_recv_buffer: Option<NonZeroUsize>,
    udp_recv_sockets: Option<NonZeroU8>,
    policy: WriteBehindConfig,
    ws_only: bool,
    wss: Option<WssOptions>,
}

fn server_options(
    mode: ServerMode,
    mut args: impl Iterator<Item = String>,
) -> AppResult<ServerOptions> {
    use std::collections::hash_map::Entry;

    const TOKEN_CONFLICT: &str = "--room-token-file and --join-token-file are mutually exclusive";

    let mut require_room_tokens = false;
    let mut options = ServerOptions::default();
    let mut has_checkpoint_option = false;
    let mut addresses = Vec::new();
    let mut origin = None;
    let mut certificate = None;
    let mut key = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--metrics-addr" => {
                options.metrics_addr = Some(option_value(&mut args, &arg)?.parse()?)
            }
            "--join-token-file" => {
                if require_room_tokens {
                    return Err(
                        "--require-room-tokens and --join-token-file are mutually exclusive".into(),
                    );
                }
                if !options.room_token_files.is_empty() {
                    return Err(TOKEN_CONFLICT.into());
                }
                options.join_token_file = Some(option_value(&mut args, &arg)?.into())
            }
            "--state-dir" if mode == ServerMode::Node => {
                return Err("serve-node uses its catalog directory for state".into());
            }
            "--state-dir" => options.state_dir = Some(option_value(&mut args, &arg)?.into()),
            "--max-rooms"
            | "--udp-recv-buffer"
            | "--udp-recv-sockets"
            | "--wss-bind"
            | "--wss-origin"
            | "--wss-cert"
            | "--wss-key"
            | "--room-token-file"
            | "--require-room-tokens"
                if mode != ServerMode::Node =>
            {
                return Err(format!("{arg} requires serve-node").into());
            }
            "--require-room-tokens" => {
                if options.join_token_file.is_some() {
                    return Err(
                        "--require-room-tokens and --join-token-file are mutually exclusive".into(),
                    );
                }
                require_room_tokens = true;
            }
            "--room-token-file" => {
                if options.join_token_file.is_some() {
                    return Err(TOKEN_CONFLICT.into());
                }
                let name = option_value(&mut args, &arg)?;
                let room = cluster::routed_room(if name == "--" {
                    value(&mut args, "literal room ID")?
                } else {
                    name
                })?;
                let Entry::Vacant(entry) = options.room_token_files.entry(room) else {
                    return Err("duplicate --room-token-file for the same room".into());
                };
                entry.insert(option_value(&mut args, "path for --room-token-file")?.into());
            }
            "--max-rooms" => options.max_rooms = Some(option_value(&mut args, &arg)?.parse()?),
            "--udp-recv-buffer" => {
                options.udp_recv_buffer = Some(option_value(&mut args, &arg)?.parse()?)
            }
            "--udp-recv-sockets" => {
                options.udp_recv_sockets = Some(option_value(&mut args, &arg)?.parse()?)
            }
            "--wss-bind" => addresses.push(option_value(&mut args, &arg)?.parse()?),
            "--wss-origin" if origin.is_none() => origin = Some(option_value(&mut args, &arg)?),
            "--wss-cert" if certificate.is_none() => {
                certificate = Some(option_value(&mut args, &arg)?.into())
            }
            "--wss-key" if key.is_none() => key = Some(option_value(&mut args, &arg)?.into()),
            "--wss-origin" | "--wss-cert" | "--wss-key" => {
                return Err(format!("duplicate {arg}").into());
            }
            "--ws-only" if mode == ServerMode::WebRoom => options.ws_only = true,
            "--ws-only" => return Err("--ws-only requires serve-web".into()),
            "--checkpoint-revs" => {
                has_checkpoint_option = true;
                options.policy.max_revisions = option_value(&mut args, &arg)?.parse()?;
            }
            "--checkpoint-ms" => {
                has_checkpoint_option = true;
                options.policy.max_delay =
                    Duration::from_millis(option_value(&mut args, &arg)?.parse()?);
            }
            _ => return Err(format!("unexpected server argument {arg}").into()),
        }
    }
    if require_room_tokens && options.room_token_files.is_empty() {
        return Err("--require-room-tokens requires at least one --room-token-file".into());
    }
    match (origin, certificate, key) {
        (None, None, None) if addresses.is_empty() => {}
        (Some(origin), Some(certificate), Some(key)) if !addresses.is_empty() => {
            options.wss = Some(WssOptions {
                addresses,
                origin,
                certificate,
                key,
            });
        }
        _ => return Err("WSS requires --wss-bind, --wss-origin, --wss-cert and --wss-key".into()),
    }
    // --state-dir can appear after either checkpoint option.
    if mode == ServerMode::NativeRoom && has_checkpoint_option && options.state_dir.is_none() {
        return Err("checkpoint options require --state-dir".into());
    }
    Ok(options)
}

#[derive(Default)]
struct JoinOptions {
    audio: Option<PathBuf>,
    join_token_file: Option<PathBuf>,
    reclaim_host: bool,
    output_device: Option<cpal::DeviceId>,
    output_offset_ms: Option<i32>,
    output_buffer_ms: Option<NonZeroU32>,
    track: Option<String>,
    seek: Option<(Duration, PosMs)>,
    pause_after: Option<Duration>,
    resume_after: Option<Duration>,
    seconds: Option<Duration>,
}

fn value(args: &mut impl Iterator<Item = String>, name: &str) -> AppResult<String> {
    args.next().ok_or_else(|| format!("missing {name}").into())
}

fn option_value(args: &mut impl Iterator<Item = String>, name: &str) -> AppResult<String> {
    let input = value(args, name)?;
    // Only exact option names are reserved. Negative offsets and paths such as
    // --demo.wav are valid values. Use ./--audio for a file named --audio.
    match input.as_str() {
        "--metrics-addr"
        | "--join-token-file"
        | "--room-token-file"
        | "--require-room-tokens"
        | "--state-dir"
        | "--max-rooms"
        | "--udp-recv-buffer"
        | "--udp-recv-sockets"
        | "--ws-only"
        | "--checkpoint-revs"
        | "--wss-bind"
        | "--wss-origin"
        | "--wss-cert"
        | "--wss-key"
        | "--checkpoint-ms"
        | "--audio"
        | "--wav"
        | "--reclaim-host"
        | "--output-device"
        | "--output-offset-ms"
        | "--output-buffer-ms"
        | "--track"
        | "--seek-after"
        | "--pause-after"
        | "--resume-after"
        | "--seconds" => Err(format!("missing {name}").into()),
        _ => Ok(input),
    }
}

fn connection_args(args: &mut impl Iterator<Item = String>) -> AppResult<ConnectionArgs> {
    Ok(ConnectionArgs {
        addr: value(args, "socket address")?.parse()?,
        room: RoomId(value(args, "room")?),
        tls_name: value(args, "TLS name")?,
        certificate: value(args, "certificate path")?.into(),
    })
}

fn seconds(args: &mut impl Iterator<Item = String>, flag: &str) -> AppResult<Duration> {
    let count: u32 = option_value(args, flag)?.parse()?;
    if count == 0 {
        return Err(format!("{flag} must be positive").into());
    }
    Ok(Duration::from_secs(u64::from(count)))
}

fn join_options(mut args: impl Iterator<Item = String>) -> AppResult<JoinOptions> {
    let mut options = JoinOptions::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--audio" | "--wav" => options.audio = Some(option_value(&mut args, &arg)?.into()),
            "--join-token-file" => {
                options.join_token_file = Some(option_value(&mut args, &arg)?.into())
            }
            "--reclaim-host" => options.reclaim_host = true,
            "--output-device" => {
                options.output_device = Some(option_value(&mut args, &arg)?.parse()?);
            }
            "--output-offset-ms" => {
                options.output_offset_ms = Some(option_value(&mut args, &arg)?.parse()?);
            }
            "--output-buffer-ms" => {
                options.output_buffer_ms = Some(option_value(&mut args, &arg)?.parse()?);
            }
            "--track" => options.track = Some(option_value(&mut args, &arg)?),
            "--seek-after" => {
                let after = seconds(&mut args, &arg)?;
                let target = option_value(&mut args, "seek position in milliseconds")?.parse()?;
                options.seek = Some((after, PosMs(target)));
            }
            "--pause-after" => options.pause_after = Some(seconds(&mut args, &arg)?),
            "--resume-after" => options.resume_after = Some(seconds(&mut args, &arg)?),
            "--seconds" => options.seconds = Some(seconds(&mut args, &arg)?),
            _ => return Err(format!("unknown option {arg}").into()),
        }
    }
    if options.track.is_none()
        && (options.pause_after.is_some()
            || options.resume_after.is_some()
            || options.seek.is_some())
    {
        return Err("--pause-after, --resume-after and --seek-after require --track".into());
    }
    if options.audio.is_none() && options.output_device.is_some() {
        return Err("--output-device requires --audio".into());
    }
    if options.audio.is_none() && options.output_offset_ms.is_some() {
        return Err("--output-offset-ms requires --audio".into());
    }
    if options.audio.is_none() && options.output_buffer_ms.is_some() {
        return Err("--output-buffer-ms requires --audio".into());
    }
    Ok(options)
}

fn export_metrics(addr: SocketAddr) -> AppResult {
    let absolute = [
        0., 1., 2., 3., 4., 5., 8., 10., 12., 14., 15., 20., 30., 50., 100., 220., 500., 1000.,
    ];
    let signed = absolute
        .iter()
        .rev()
        .copied()
        .filter(|value| *value > 0.0)
        .map(|value| -value)
        .chain(absolute)
        .collect::<Vec<_>>();
    PrometheusBuilder::new()
        .with_http_listener(addr)
        .idle_timeout(
            MetricKindMask::GAUGE | MetricKindMask::HISTOGRAM,
            Some(Duration::from_secs(60 * 60)),
        )
        .set_buckets_for_metric(Matcher::Full(DRIFT_METRIC.into()), &signed)?
        .set_buckets_for_metric(Matcher::Full(ABS_DRIFT_METRIC.into()), &absolute)?
        .install()?;
    Ok(())
}

async fn read_join_token(path: Option<&Path>) -> AppResult<Option<MembershipSecret>> {
    let Some(path) = path else {
        return Ok(None);
    };
    Ok(Some(read_token_file(path, "--join-token-file").await?))
}

async fn read_token_file(path: &Path, flag: &str) -> AppResult<MembershipSecret> {
    let mut bytes = Vec::with_capacity(33);
    tokio::fs::File::open(path)
        .await?
        .take(33)
        .read_to_end(&mut bytes)
        .await?;
    let secret = bytes
        .try_into()
        .map_err(|_| format!("{flag} requires a file containing exactly 32 bytes"))?;
    Ok(MembershipSecret::new(secret))
}

async fn run_server(
    args: ConnectionArgs,
    metrics_addr: Option<SocketAddr>,
    join_token: Option<MembershipSecret>,
    state_dir: Option<&Path>,
    policy: WriteBehindConfig,
) -> AppResult {
    let shutdown = server_shutdown()?;
    let state_dir = state_dir.map(Path::to_path_buf);
    let (store, identity) = tokio::task::spawn_blocking(move || {
        let store = state_dir.map(RoomStore::open).transpose()?;
        let identity = load_identity(args.tls_name, store.as_ref())?;
        Ok::<_, Box<dyn Error + Send + Sync>>((store, identity))
    })
    .await?
    .map_err(|error| -> Box<dyn Error> { error })?;
    let endpoint =
        lmp_quic::server_endpoint(args.addr, identity.certificate.clone(), identity.key.into())?;
    if let Some(addr) = metrics_addr {
        export_metrics(addr)?;
    }
    export_certificate(
        &args.certificate,
        identity.certificate.as_ref(),
        store.is_some(),
    )
    .await?;
    writeln!(
        io::stdout().lock(),
        "listening={} room={} certificate={}",
        endpoint.local_addr()?,
        args.room.0,
        args.certificate.display(),
    )?;

    let config = RoomConfig {
        join_token,
        ..RoomConfig::default()
    };
    if let Some(store) = store {
        serve_persistent_with_policy(endpoint, args.room, config, store, policy, shutdown).await?;
        return Ok(());
    }
    let server = serve(endpoint.clone(), args.room, config);
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => result?,
        signal = shutdown => {
            signal?;
            endpoint.close(quinn::VarInt::from_u32(0), b"demo stopped");
            server.await?;
        }
    }
    endpoint.wait_idle().await;
    Ok(())
}

fn load_identity(
    tls_name: String,
    store: Option<&RoomStore>,
) -> Result<ServerIdentity, Box<dyn Error + Send + Sync>> {
    if let Some(store) = store
        && let Some(identity) = store.load_identity()?
    {
        return Ok(identity);
    }
    let tls = rcgen::generate_simple_self_signed(vec![tls_name])?;
    let identity = ServerIdentity {
        certificate: tls.cert.der().clone(),
        key: PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()),
    };
    if let Some(store) = store {
        store.save_identity(&identity)?;
    }
    Ok(identity)
}

async fn export_certificate(path: &Path, cert: &[u8], reuse: bool) -> AppResult {
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
    {
        Ok(mut output) => {
            output.write_all(cert).await?;
            output.sync_all().await?;
        }
        Err(error) if reuse && error.kind() == io::ErrorKind::AlreadyExists => {
            if tokio::fs::read(path).await? != cert {
                return Err(format!(
                    "certificate at {} does not match the saved TLS identity",
                    path.display()
                )
                .into());
            }
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn server_shutdown() -> io::Result<impl Future<Output = io::Result<()>>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        Ok(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            Ok(())
        })
    }
    #[cfg(not(unix))]
    Ok(tokio::signal::ctrl_c())
}

async fn wait_until(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn transport_lost(error: &QuicClientError) -> bool {
    matches!(
        error,
        QuicClientError::Connection(_)
            | QuicClientError::ConnectionSilent
            | QuicClientError::ControlRateLimited
            | QuicClientError::ServerRestarting
            | QuicClientError::ControlClosed
            | QuicClientError::Frame(FrameError::Read(_) | FrameError::Write(_))
            | QuicClientError::Datagram(quinn::SendDatagramError::ConnectionLost(_))
    )
}

async fn rejoin_until_exit(
    client: &mut QuicSession,
    active: &mut ActiveTarget,
    args: &ClientArgs,
    stop: Option<Instant>,
    mut shutdown: Pin<&mut impl Future<Output = io::Result<()>>>,
) -> AppResult<bool> {
    let mut delay_ms = 250;
    loop {
        let jitter = getrandom::u32().unwrap_or_default() % (delay_ms / 4 + 1);
        let attempt = async {
            let delay =
                Duration::from_millis(u64::from(delay_ms + jitter)).max(client.restart_delay());
            tokio::time::sleep(delay).await;
            if matches!(&args.target, ClientTarget::Routed { .. }) {
                let next = args.target.resolve(&args.room).await?;
                client
                    .reconnect(&next.endpoint, next.remote, &args.tls_name)
                    .await?;
                *active = next;
            } else {
                client
                    .reconnect(&active.endpoint, active.remote, &args.tls_name)
                    .await?;
            }
            Ok::<_, Box<dyn Error>>(())
        };
        let result = tokio::select! {
            result = attempt => result,
            _ = wait_until(stop) => return Ok(false),
            signal = shutdown.as_mut() => {
                signal?;
                return Ok(false);
            }
        };
        match result {
            Ok(()) => return Ok(true),
            Err(error) => {
                writeln!(io::stderr().lock(), "rejoin attempt failed ({error})")?;
                delay_ms = (delay_ms * 2).min(4_000);
            }
        }
    }
}

fn print_position(client: &mut QuicSession, id: ClientId, audio: AudioReport) -> AppResult {
    let playhead = client.position();
    let snapshot = client.snapshot().ok_or("missing room state")?;
    let track = snapshot
        .queue
        .first()
        .map_or("-", |entry| &entry.content.id);
    let mut stdout = io::stdout().lock();
    let is_host = snapshot.host == Some(id);
    if let Some(position) = playhead {
        write!(
            stdout,
            "position_ms={} members={} track={track:?} host={is_host}",
            position.0,
            snapshot.members.len(),
        )?;
    } else {
        write!(
            stdout,
            "position_ms=- members={} track={track:?} host={is_host}",
            snapshot.members.len()
        )?;
    }
    if let Some(sample) = audio.measurement {
        write!(
            stdout,
            " rendered_ms={} expected_ms={} playback_at_ns={}",
            sample.rendered.0, sample.expected.0, sample.playback_at_ns,
        )?;
    }
    if audio.resampling.blocks != 0 {
        write!(stdout, " {}", audio.resampling)?;
    }
    writeln!(stdout)?;
    Ok(())
}

// Suggest has no acceptance reply. Only a queue update or a full snapshot
// can confirm that our proposal, rather than a concurrent one, is first.
async fn start_track(
    client: &mut QuicSession,
    id: ClientId,
    track: &Content,
    reclaiming: bool,
) -> AppResult {
    let mut suggested = false;
    loop {
        let snapshot = client.snapshot().ok_or("missing room state")?;
        if snapshot.host != Some(id) {
            if !reclaiming || suggested {
                return Err("--track requires host authority to start playback".into());
            }
        } else if let Some(head) = snapshot.queue.first() {
            if head.added_by != Some(id)
                || head.content.provider != track.provider
                || head.content.id != track.id
                || head.content.fingerprint != track.fingerprint
            {
                return Err(
                    "--track could not confirm the requested track at the head of the queue".into(),
                );
            }
            // A reconnect can restore the suggestion or even a playing track.
            if snapshot.state == PlaybackState::Paused {
                client
                    .send(ClientMessage::Intent(Intent {
                        action: PlayAction::Play,
                        at_host_time: None,
                    }))
                    .await?;
            }
            return Ok(());
        } else if !suggested {
            client
                .send(ClientMessage::Suggest(Suggest {
                    track: track.clone(),
                    client_seq: 0,
                }))
                .await?;
            suggested = true;
        }
        client.drive().await?;
    }
}

async fn run_client(args: ClientArgs, options: JoinOptions) -> AppResult {
    let join_token = read_join_token(options.join_token_file.as_deref()).await?;
    let pcm = options
        .audio
        .as_deref()
        .map(|path| Pcm::load(path).map_err(|error| format!("{}: {error}", path.display())))
        .transpose()?;
    let mut active = args.target.resolve(&args.room).await?;
    let mut id = [0; 16];
    getrandom::fill(&mut id)?;
    let id = ClientId(id);
    let session = Session::new(args.room.clone(), id);
    let session = if pcm.is_some() {
        session.with_drift_canary()
    } else {
        session
    };
    let mut client = QuicSession::connect_session_with_token(
        &active.endpoint,
        active.remote,
        &args.tls_name,
        session,
        join_token,
    )
    .await?;
    let snapshot = client.snapshot().ok_or("missing Welcome")?;
    let is_host = snapshot.host == Some(id);
    if options.track.is_some() && (!is_host || !snapshot.queue.is_empty()) {
        // Deliver the explicit departure before shutting down the runtime.
        drop(client);
        active.endpoint.wait_idle().await;
        return Err(if is_host {
            "--track requires an empty queue"
        } else {
            "--track requires joining an empty room as host"
        }
        .into());
    }
    let mut audio = pcm
        .map(|pcm| {
            Audio::open(
                pcm,
                client.clock(),
                options.output_device.as_ref(),
                options.output_offset_ms.unwrap_or_default(),
                options.output_buffer_ms,
            )
        })
        .transpose()?;
    writeln!(
        io::stdout().lock(),
        "joined={} members={} host={is_host}",
        snapshot.room.0,
        snapshot.members.len(),
    )?;

    let mut pending_track = options.track.map(|track| {
        if let Some(audio) = &audio {
            audio.track(track)
        } else {
            Content {
                provider: "local".into(),
                id: track,
                duration_hint: None,
                fingerprint: None,
            }
        }
    });

    let start = Instant::now();
    let stop = options.seconds.map(|duration| start + duration);
    // A rejected proposal can be silent in v0. Bound this wait even if the
    // server keeps answering probes or the transport has to reconnect.
    let track_timeout = Duration::from_secs(5);
    let track_deadline = start + options.seconds.unwrap_or(track_timeout).min(track_timeout);
    let track_timeout_error = "--track timed out waiting for queue confirmation";
    let mut pause = options.pause_after.map(|duration| start + duration);
    let mut resume = options.resume_after.map(|duration| start + duration);
    let mut seek = options
        .seek
        .map(|(delay, position)| (start + delay, position));
    let mut reported_seek = None;
    let mut reported_ready = None;
    let mut reclaim_after_rejoin = false;
    let mut reported_diagnostics = SessionDiagnostics::default();
    let mut status = interval(Duration::from_secs(1));
    status.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    loop {
        let step: AppResult<bool> = async {
        let diagnostics = client.diagnostics();
        if diagnostics.skew_limited && !reported_diagnostics.skew_limited {
            writeln!(io::stderr().lock(), "Room clock skew was limited to ±500 ppm.")?;
        }
        if diagnostics.rate_rejected && !reported_diagnostics.rate_rejected {
            writeln!(io::stderr().lock(), "Room playback rate was rejected. Expected a stopped timeline or 0.25× to 4×.")?;
        }
        reported_diagnostics = diagnostics;
        let reclaiming = std::mem::take(&mut reclaim_after_rejoin);
        if reclaiming {
            client.request_host_reclaim().await?;
        }
        if let Some(track) = &pending_track {
            tokio::select! {
                result = start_track(&mut client, id, track, reclaiming) => result?,
                _ = sleep_until(track_deadline) => return Err(track_timeout_error.into()),
                signal = shutdown.as_mut() => {
                    signal?;
                    return Ok(false);
                }
            }
            pending_track = None;
        }
        if let Some(audio) = &mut audio
            && !audio.update(&client)?
            && client
                .snapshot()
                .is_some_and(|snapshot| !snapshot.queue.is_empty())
        {
            return Err(
                "local audio file does not match the room's current track fingerprint".into(),
            );
        }
        if let Some(request) = client.take_drift_canary()
            && let Some(sample) = audio.as_mut().and_then(|audio| audio.report().measurement)
        {
            client.reply_to_drift_canary(request, sample).await?;
        }
        if client.snapshot().is_some_and(|snapshot| snapshot.state == PlaybackState::Suspending) {
            reported_ready = None;
            if let Some(request) = client.active_group_seek()
                && reported_seek != Some(request)
            {
                let readiness = audio.as_ref().map_or(
                    SetReady {
                        ready: true,
                        buffered_until: None,
                    },
                    |audio| audio.readiness(request.target),
                );
                if client.report_group_seek_readiness(request, readiness).await? {
                    reported_seek = Some(request);
                    writeln!(
                        io::stdout().lock(),
                        "seek_ready_target_ms={} ready={}",
                        request.target.0,
                        readiness.ready,
                    )?;
                }
            }
        } else if let Some(position) = client.position()
            && let Some(version) = client.version()
            && let Some(member) = client.snapshot().and_then(|snapshot| {
                snapshot.members.iter().find(|member| member.client_id == id)
            })
        {
            let readiness = audio.as_ref().map_or(
                SetReady { ready: false, buffered_until: None },
                |audio| audio.readiness(position),
            );
            if (member.ready, member.buffered_until) != (readiness.ready, readiness.buffered_until)
                && reported_ready != Some((version, readiness))
            {
                client.send(ClientMessage::SetReady(readiness)).await?;
                reported_ready = Some((version, readiness));
            }
        }
        tokio::select! {
            result = client.drive() => result?,
            _ = status.tick() => {
                print_position(&mut client, id, audio.as_mut().map(Audio::report).unwrap_or_default())?;
            }
            _ = wait_until(pause) => {
                pause = None;
                client.send(ClientMessage::Intent(Intent {
                    action: PlayAction::Pause,
                    at_host_time: None,
                })).await?;
            }
            _ = wait_until(resume) => {
                resume = None;
                client.send(ClientMessage::Intent(Intent {
                    action: PlayAction::Play,
                    at_host_time: None,
                })).await?;
            }
            _ = wait_until(seek.map(|(deadline, _)| deadline)) => {
                if let Some((_, pos_ms)) = seek.take() {
                    client.send(ClientMessage::Intent(Intent {
                        action: PlayAction::Seek { pos_ms },
                        at_host_time: None,
                    })).await?;
                }
            }
            _ = wait_until(stop) => return Ok(false),
            signal = shutdown.as_mut() => {
                signal?;
                return Ok(false);
            }
        }
        Ok(true)
        }.await;

        match step {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                if client.was_superseded()
                    || !error
                        .downcast_ref::<QuicClientError>()
                        .is_some_and(transport_lost)
                {
                    drop(client);
                    active.endpoint.wait_idle().await;
                    return Err(error);
                }
                client.prepare_reconnect().await;
                if let Some(audio) = &mut audio {
                    audio.update(&client)?;
                }
                writeln!(
                    io::stderr().lock(),
                    "room transport lost ({error}). Rejoining."
                )?;
                let rejoin_deadline = pending_track.as_ref().map(|_| track_deadline).or(stop);
                if !rejoin_until_exit(
                    &mut client,
                    &mut active,
                    &args,
                    rejoin_deadline,
                    shutdown.as_mut(),
                )
                .await?
                {
                    if pending_track.is_some() && Instant::now() >= track_deadline {
                        return Err(track_timeout_error.into());
                    }
                    break;
                }
                reported_seek = None;
                reported_ready = None;
                reported_diagnostics = SessionDiagnostics::default();
                reclaim_after_rejoin = options.reclaim_host;
                let snapshot = client.snapshot().ok_or("missing reconnect snapshot")?;
                writeln!(
                    io::stdout().lock(),
                    "reconnected={} members={}",
                    snapshot.room.0,
                    snapshot.members.len()
                )?;
            }
        }
    }
    if let Some(audio) = audio {
        let (summary, events) = audio.finish().await?;
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "audio_summary {}", summary.resampling)?;
        writeln!(
            stdout,
            "audio_timing playing_callbacks={} output_xruns={} max_callback_excess_ns={} max_callback_excess_at_ns={} realtime_denied={}",
            summary.timing.callbacks,
            events.xruns,
            summary.timing.max_excess_ns,
            summary.timing.max_excess_at_ns,
            events.realtime_denied,
        )?;
    }
    drop(client);
    active.endpoint.wait_idle().await;
    Ok(())
}

async fn run() -> AppResult {
    let mut args = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| "arguments must be valid UTF-8")
        })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter();
    match args.next().as_deref() {
        None | Some("--help" | "-h") => {
            write!(io::stdout().lock(), "{USAGE}")?;
            Ok(())
        }
        Some("serve") => {
            let settings = connection_args(&mut args)?;
            let options = server_options(ServerMode::NativeRoom, args)?;
            let join_token = read_join_token(options.join_token_file.as_deref()).await?;
            run_server(
                settings,
                options.metrics_addr,
                join_token,
                options.state_dir.as_deref(),
                options.policy,
            )
            .await
        }
        Some("serve-node") => cluster::node_command(args).await,
        Some("serve-web") => browser::serve_command(args).await,
        Some("rebalance") => cluster::rebalance_command(args).await,
        Some("route") => cluster::route_command(args).await,
        Some("join") => {
            let settings = connection_args(&mut args)?;
            let client = ClientArgs {
                target: ClientTarget::Direct(settings.addr, settings.certificate),
                room: settings.room,
                tls_name: settings.tls_name,
            };
            run_client(client, join_options(args)?).await
        }
        Some("join-cluster") => {
            let routing = value(&mut args, "routing file")?.into();
            let room = cluster::routed_room(value(&mut args, "room")?)?;
            let tls_name = value(&mut args, "TLS name")?;
            let certificates = value(&mut args, "certificate directory")?.into();
            let client = ClientArgs {
                target: ClientTarget::Routed {
                    routing,
                    certificates,
                },
                room,
                tls_name,
            };
            run_client(client, join_options(args)?).await
        }
        Some(other) => Err(format!("unknown command {other}; see lmp --help").into()),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "lmp: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AppResult, ServerMode, connection_args, join_options, server_options};

    #[test]
    fn node_accepts_a_token_file_for_each_room() -> AppResult {
        let options = server_options(
            ServerMode::Node,
            [
                "--room-token-file",
                "room one",
                "first.token",
                "--max-rooms",
                "2",
                "--room-token-file",
                "二",
                "--second.token",
                "--require-room-tokens",
                "--room-token-file",
                "--",
                "--state-dir",
                "third.token",
            ]
            .map(str::to_owned)
            .into_iter(),
        )?;
        assert!(options.join_token_file.is_none());
        assert_eq!(options.max_rooms, Some(2));
        assert_eq!(
            options.room_token_files,
            std::collections::HashMap::from([
                (super::RoomId("room one".into()), "first.token".into()),
                (super::RoomId("二".into()), "--second.token".into()),
                (super::RoomId("--state-dir".into()), "third.token".into()),
            ])
        );
        Ok(())
    }

    #[test]
    fn node_validates_token_room_ids_before_reading_the_path() -> AppResult {
        let max = lmp_quic::MAX_ROUTED_ROOM_BYTES;
        for room in [String::new(), "é".repeat(max / 2 + 1)] {
            let error = server_options(
                ServerMode::Node,
                ["--room-token-file".into(), room].into_iter(),
            )
            .err()
            .ok_or("invalid room ID was accepted")?;
            assert_eq!(
                error.to_string(),
                format!("room ID must have 1–{max} UTF-8 bytes")
            );
        }
        Ok(())
    }

    #[test]
    fn option_values_keep_signed_offsets_and_flag_like_paths() -> AppResult {
        let mut positional = ["127.0.0.1:0", "--track", "localhost", "--audio"]
            .map(str::to_owned)
            .into_iter();
        let connection = connection_args(&mut positional)?;
        assert_eq!(connection.room.0, "--track");
        let options = join_options(
            ["--audio", "--demo.wav", "--output-offset-ms", "-12"]
                .map(str::to_owned)
                .into_iter(),
        )?;
        assert_eq!(
            options.audio.as_deref(),
            Some(std::path::Path::new("--demo.wav"))
        );
        assert_eq!(options.output_offset_ms, Some(-12));
        Ok(())
    }

    #[test]
    fn checkpoint_options_allow_state_dir_in_either_order() -> AppResult {
        for flags in [
            [
                "--checkpoint-revs",
                "3",
                "--checkpoint-ms",
                "40",
                "--state-dir",
                "state",
            ],
            [
                "--state-dir",
                "state",
                "--checkpoint-ms",
                "40",
                "--checkpoint-revs",
                "3",
            ],
        ] {
            let options =
                server_options(ServerMode::NativeRoom, flags.map(str::to_owned).into_iter())?;
            assert_eq!(
                options.state_dir.as_deref(),
                Some(std::path::Path::new("state"))
            );
            assert_eq!(options.policy.max_revisions, 3);
            assert_eq!(
                options.policy.max_delay,
                std::time::Duration::from_millis(40)
            );
        }
        Ok(())
    }

    #[test]
    fn output_device_can_be_selected_for_audio_playback() -> AppResult {
        let host = *cpal::ALL_HOSTS.first().ok_or("missing audio backend")?;
        let id = cpal::DeviceId::new(host, "test:device");
        let options = join_options(
            [
                "--audio".into(),
                "track.wav".into(),
                "--output-device".into(),
                id.to_string(),
            ]
            .into_iter(),
        )?;
        let missing_audio = join_options(["--output-device".into(), id.to_string()].into_iter())
            .err()
            .ok_or("output device was accepted without audio")?;
        assert_eq!(
            missing_audio.to_string(),
            "--output-device requires --audio"
        );
        assert_eq!(options.output_device, Some(id));
        Ok(())
    }

    #[test]
    fn output_buffer_requires_audio_and_a_positive_duration() -> AppResult {
        let options = join_options(
            ["--audio", "track.wav", "--output-buffer-ms", "25"]
                .map(str::to_owned)
                .into_iter(),
        )?;
        assert_eq!(
            options.output_buffer_ms.map(std::num::NonZeroU32::get),
            Some(25)
        );
        let missing_audio =
            join_options(["--output-buffer-ms", "25"].map(str::to_owned).into_iter())
                .err()
                .ok_or("output buffer was accepted without audio")?;
        assert_eq!(
            missing_audio.to_string(),
            "--output-buffer-ms requires --audio"
        );
        assert!(
            join_options(
                ["--audio", "track.wav", "--output-buffer-ms", "0"]
                    .map(str::to_owned)
                    .into_iter()
            )
            .is_err()
        );
        Ok(())
    }
}
