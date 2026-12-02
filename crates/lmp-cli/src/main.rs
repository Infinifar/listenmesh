//! A single-room QUIC server and client for the LAN transport demo.

#![forbid(unsafe_code)]

use std::error::Error;
use std::io::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use lmp_client::quic::QuicSession;
use lmp_core::message::{
    ClientId, ClientMessage, Content, Intent, PlayAction, RoomId, SetReady, Suggest,
};
use lmp_core::time::PosMs;
use lmp_server::quic::serve;
use lmp_server::room::RoomConfig;
use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::io::AsyncWriteExt as _;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until};

type AppResult<T = ()> = Result<T, Box<dyn Error>>;

const USAGE: &str = "Usage:
  lmp serve <bind-addr> <room> <tls-name> <certificate.der>
  lmp join <server-addr> <room> <tls-name> <certificate.der>
           [--track <local-id>] [--seek-after <seconds> <position-ms>]
           [--pause-after <seconds>] [--seconds <seconds>]

The first client becomes host. --track adds a local content reference and starts
its room timeline. The demo displays the synchronized position.
";

struct ConnectionArgs {
    addr: SocketAddr,
    room: RoomId,
    tls_name: String,
    certificate: PathBuf,
}

#[derive(Default)]
struct JoinOptions {
    track: Option<String>,
    seek: Option<(Duration, PosMs)>,
    pause_after: Option<Duration>,
    seconds: Option<Duration>,
}

fn value(args: &mut impl Iterator<Item = String>, name: &str) -> AppResult<String> {
    args.next().ok_or_else(|| format!("missing {name}").into())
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
    let count: u32 = value(args, flag)?.parse()?;
    if count == 0 {
        return Err(format!("{flag} must be positive").into());
    }
    Ok(Duration::from_secs(u64::from(count)))
}

fn join_options(mut args: impl Iterator<Item = String>) -> AppResult<JoinOptions> {
    let mut options = JoinOptions::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--track" => options.track = Some(value(&mut args, "--track")?),
            "--seek-after" => {
                let after = seconds(&mut args, &arg)?;
                let target = value(&mut args, "seek position in milliseconds")?.parse()?;
                options.seek = Some((after, PosMs(target)));
            }
            "--pause-after" => options.pause_after = Some(seconds(&mut args, &arg)?),
            "--seconds" => options.seconds = Some(seconds(&mut args, &arg)?),
            _ => return Err(format!("unknown option {arg}").into()),
        }
    }
    if options.track.is_none() && (options.pause_after.is_some() || options.seek.is_some()) {
        return Err("--pause-after and --seek-after require --track".into());
    }
    Ok(options)
}

async fn run_server(args: ConnectionArgs) -> AppResult {
    let tls = rcgen::generate_simple_self_signed(vec![args.tls_name])?;
    let certificate = tls.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der());
    let endpoint = lmp_quic::server_endpoint(args.addr, certificate.clone(), key.into())?;
    let mut output = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&args.certificate)
        .await?;
    output.write_all(certificate.as_ref()).await?;
    output.flush().await?;
    drop(output);
    writeln!(
        io::stdout().lock(),
        "listening={} room={} certificate={}",
        endpoint.local_addr()?,
        args.room.0,
        args.certificate.display(),
    )?;

    let server = serve(endpoint.clone(), args.room, RoomConfig::default());
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => result?,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            endpoint.close(quinn::VarInt::from_u32(0), b"demo stopped");
            server.await?;
        }
    }
    endpoint.wait_idle().await;
    Ok(())
}

async fn wait_until(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn print_position(client: &mut QuicSession) -> AppResult {
    let playhead = client.position();
    let snapshot = client.snapshot().ok_or("missing room state")?;
    let track = snapshot
        .queue
        .first()
        .map_or("-", |entry| &entry.content.id);
    let mut stdout = io::stdout().lock();
    if let Some(position) = playhead {
        writeln!(
            stdout,
            "position_ms={} members={} track={track:?}",
            position.0,
            snapshot.members.len(),
        )?;
    } else {
        writeln!(
            stdout,
            "position_ms=- members={} track={track:?}",
            snapshot.members.len()
        )?;
    }
    Ok(())
}

async fn run_client(args: ConnectionArgs, options: JoinOptions) -> AppResult {
    let certificate = CertificateDer::from(tokio::fs::read(args.certificate).await?);
    let bind_ip = if args.addr.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    };
    let endpoint = lmp_quic::client_endpoint(SocketAddr::new(bind_ip, 0), certificate)?;
    let mut id = [0; 16];
    getrandom::fill(&mut id)?;
    let id = ClientId(id);
    let mut client =
        QuicSession::connect(&endpoint, args.addr, &args.tls_name, args.room, id).await?;
    let snapshot = client.snapshot().ok_or("missing Welcome")?;
    let is_host = snapshot.host == Some(id);
    writeln!(
        io::stdout().lock(),
        "joined={} members={} host={is_host}",
        snapshot.room.0,
        snapshot.members.len(),
    )?;

    if let Some(track) = options.track {
        if !is_host {
            return Err("--track requires joining an empty room as host".into());
        }
        client
            .send(ClientMessage::Suggest(Suggest {
                track: Content {
                    provider: "local".into(),
                    id: track,
                    duration_hint: None,
                    fingerprint: None,
                },
                client_seq: 0,
            }))
            .await?;
        client
            .send(ClientMessage::Intent(Intent {
                action: PlayAction::Play,
                at_host_time: None,
            }))
            .await?;
    }

    let start = Instant::now();
    let stop = options.seconds.map(|duration| start + duration);
    let mut pause = options.pause_after.map(|duration| start + duration);
    let mut seek = options
        .seek
        .map(|(delay, position)| (start + delay, position));
    let mut reported_seek = None;
    let mut status = interval(Duration::from_secs(1));
    status.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        // This playhead demo has no audio pipeline to buffer.
        if let Some(request) = client.active_group_seek()
            && reported_seek != Some(request)
            && client
                .report_group_seek_readiness(
                    request,
                    SetReady {
                        ready: true,
                        buffered_until: None,
                    },
                )
                .await?
        {
            reported_seek = Some(request);
            writeln!(
                io::stdout().lock(),
                "seek_ready_target_ms={}",
                request.target.0
            )?;
        }
        tokio::select! {
            result = client.drive() => result?,
            _ = status.tick() => print_position(&mut client)?,
            _ = wait_until(pause) => {
                pause = None;
                client.send(ClientMessage::Intent(Intent {
                    action: PlayAction::Pause,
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
            _ = wait_until(stop) => break,
            signal = tokio::signal::ctrl_c() => {
                signal?;
                break;
            }
        }
    }
    drop(client);
    endpoint.wait_idle().await;
    Ok(())
}

async fn run() -> AppResult {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None | Some("--help" | "-h") => {
            write!(io::stdout().lock(), "{USAGE}")?;
            Ok(())
        }
        Some("serve") => {
            let settings = connection_args(&mut args)?;
            if let Some(extra) = args.next() {
                return Err(format!("unexpected serve argument {extra}").into());
            }
            run_server(settings).await
        }
        Some("join") => {
            let settings = connection_args(&mut args)?;
            run_client(settings, join_options(args)?).await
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
