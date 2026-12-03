//! Exercise room placement, node crash recovery and offline room migration.

#![cfg(any(unix, windows))]

use std::error::Error;
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use lmp_client::quic::{QuicClientError, QuicSession};
use lmp_core::message::{
    ClientId, ClientMessage, Content, Intent, PlayAction, PlaybackState, RoomId, Suggest,
};
use lmp_quic::client_endpoint;
use quinn::rustls::pki_types::CertificateDer;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::time::timeout;

mod support;

use support::lmp;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const NAME: &str = "listenmesh.test";
const TIMEOUT: Duration = Duration::from_secs(10);

struct Cluster {
    directory: tempfile::TempDir,
    alpha: SocketAddr,
    beta: SocketAddr,
}

impl Cluster {
    fn new() -> TestResult<Self> {
        let alpha = UdpSocket::bind("127.0.0.1:0")?;
        let beta = UdpSocket::bind("127.0.0.1:0")?;
        Ok(Self {
            directory: tempfile::tempdir()?,
            alpha: alpha.local_addr()?,
            beta: beta.local_addr()?,
        })
    }

    fn catalog(&self) -> PathBuf {
        self.directory.path().join("catalog")
    }

    fn certificate(&self, node: &str) -> PathBuf {
        self.directory.path().join(format!("{node}.der"))
    }

    async fn rebalance(&self, include_beta: bool) -> TestResult<Output> {
        let input = self.directory.path().join("nodes.txt");
        let mut layout = format!("alpha {}\n", self.alpha);
        if include_beta {
            use std::fmt::Write as _;
            writeln!(layout, "beta {}", self.beta)?;
        }
        tokio::fs::write(&input, layout).await?;
        Ok(timeout(
            TIMEOUT,
            lmp()
                .arg("rebalance")
                .arg(self.catalog())
                .arg(input)
                .output(),
        )
        .await??)
    }

    async fn owner(&self, room: &RoomId) -> TestResult<String> {
        let output = timeout(
            TIMEOUT,
            lmp()
                .arg("route")
                .arg(self.catalog().join("routing.conf"))
                .arg(&room.0)
                .output(),
        )
        .await??;
        Ok(String::from_utf8(success(output)?.stdout)?)
    }

    async fn start(&self, node: &str, bind: SocketAddr, options: &[&str]) -> TestResult<Child> {
        self.start_with_report(node, bind, options)
            .await
            .map(|(server, _)| server)
    }

    async fn start_with_report(
        &self,
        node: &str,
        bind: SocketAddr,
        options: &[&str],
    ) -> TestResult<(Child, String)> {
        let mut server = lmp()
            .arg("serve-node")
            .arg(bind.to_string())
            .arg(self.catalog())
            .arg(node)
            .arg(NAME)
            .arg(self.certificate(node))
            .args(["--checkpoint-revs", "3", "--checkpoint-ms", "60000"])
            .args(options)
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = server.stdout.take().ok_or("missing node stdout")?;
        let line = timeout(TIMEOUT, BufReader::new(stdout).lines().next_line())
            .await??
            .ok_or("node stopped before listening")?;
        assert!(line.starts_with(&format!("listening={bind} ")), "{line}");
        Ok((server, line))
    }
}

fn success(output: Output) -> TestResult<Output> {
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(output)
}

async fn endpoint(certificate: &Path) -> TestResult<quinn::Endpoint> {
    let certificate = CertificateDer::from(tokio::fs::read(certificate).await?);
    Ok(client_endpoint("127.0.0.1:0".parse()?, certificate)?)
}

async fn fill(client: &mut QuicSession, label: &str, count: u32) -> TestResult {
    for client_seq in 0..count {
        client
            .send(ClientMessage::Suggest(Suggest {
                track: Content {
                    provider: "local".into(),
                    id: format!("{label}-{client_seq}"),
                    duration_hint: None,
                    fingerprint: None,
                },
                client_seq,
            }))
            .await?;
    }
    timeout(TIMEOUT, async {
        while client
            .snapshot()
            .is_none_or(|room| room.queue.len() < count as usize)
        {
            client.drive().await?;
        }
        Ok::<_, Box<dyn Error>>(())
    })
    .await?
}

#[cfg(unix)]
async fn stop(server: &mut Child) -> TestResult {
    let pid = server.id().ok_or("node already stopped")?;
    assert!(
        tokio::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .await?
            .success()
    );
    assert!(timeout(TIMEOUT, server.wait()).await??.success());
    Ok(())
}

#[cfg(windows)]
async fn stop(server: &mut Child) -> TestResult {
    timeout(TIMEOUT, server.kill()).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rooms_recover_after_a_node_crash_and_move_to_the_new_owner() -> TestResult {
    let cluster = Cluster::new()?;
    let moved = RoomId("moved-room".into());
    let stayed = RoomId("other-room".into());
    success(cluster.rebalance(false).await?)?;
    assert_eq!(
        cluster.owner(&moved).await?.trim(),
        format!("alpha {}", cluster.alpha)
    );
    let mut alpha = cluster.start("alpha", cluster.alpha, &[]).await?;
    let alpha_endpoint = endpoint(&cluster.certificate("alpha")).await?;
    let mover = ClientId([1; 16]);
    let resident = ClientId([2; 16]);
    let mut moving =
        QuicSession::connect(&alpha_endpoint, cluster.alpha, NAME, moved.clone(), mover).await?;
    let mut staying = QuicSession::connect(
        &alpha_endpoint,
        cluster.alpha,
        NAME,
        stayed.clone(),
        resident,
    )
    .await?;
    fill(&mut moving, "move", 6).await?;
    fill(&mut staying, "stay", 4).await?;
    let before = moving
        .version()
        .ok_or("missing initial moving room version")?;
    let stay_before = staying
        .version()
        .ok_or("missing initial resident room version")?;

    assert!(!cluster.rebalance(true).await?.status.success());
    assert_eq!(
        cluster.owner(&moved).await?.trim(),
        format!("alpha {}", cluster.alpha)
    );
    alpha.kill().await?;
    // Windows stops the node by terminating the child. Commit each revision
    // during the migration setup so the last published state survives it.
    let options: &[&str] = if cfg!(windows) {
        &["--checkpoint-revs", "0"]
    } else {
        &[]
    };
    let mut alpha = cluster.start("alpha", cluster.alpha, options).await?;
    timeout(
        TIMEOUT,
        moving.reconnect(&alpha_endpoint, cluster.alpha, NAME),
    )
    .await??;
    timeout(
        TIMEOUT,
        staying.reconnect(&alpha_endpoint, cluster.alpha, NAME),
    )
    .await??;
    let pre_move = moving
        .version()
        .ok_or("missing recovered moving room version")?;
    let stay_pre_move = staying
        .version()
        .ok_or("missing recovered resident room version")?;
    assert_eq!(pre_move.0.0, before.0.0 + 1);
    assert!(pre_move.1 > before.1);
    assert_eq!(stay_pre_move.0.0, stay_before.0.0 + 1);
    assert!(stay_pre_move.1 > stay_before.1);
    for (client, label, host) in [(&moving, "move", mover), (&staying, "stay", resident)] {
        let snapshot = client.snapshot().ok_or("missing recovered snapshot")?;
        assert_eq!(snapshot.host, Some(host));
        assert_eq!(snapshot.queue.len(), 3);
        assert!(
            snapshot
                .queue
                .iter()
                .all(|entry| entry.content.id.starts_with(label))
        );
    }
    moving
        .send(ClientMessage::Intent(Intent {
            action: PlayAction::Play,
            at_host_time: None,
        }))
        .await?;
    let before_transfer = timeout(TIMEOUT, async {
        loop {
            if moving.playback_state() == Some(PlaybackState::Playing) {
                return moving
                    .snapshot()
                    .map(|room| room.timeline)
                    .ok_or_else(|| Box::<dyn Error>::from("missing playing timeline"));
            }
            moving.drive().await?;
        }
    })
    .await??;

    let mut listening = lmp()
        .arg("join-cluster")
        .arg(cluster.catalog().join("routing.conf"))
        .arg(&moved.0)
        .arg(NAME)
        .arg(cluster.directory.path())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = listening.stdout.take().ok_or("missing listener stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let joined = timeout(TIMEOUT, lines.next_line())
        .await??
        .ok_or("cluster client did not join")?;
    assert!(joined.starts_with("joined=moved-room "), "{joined}");

    stop(&mut alpha).await?;
    success(cluster.rebalance(true).await?)?;
    assert_eq!(
        cluster.owner(&moved).await?.trim(),
        format!("beta {}", cluster.beta)
    );
    assert_eq!(
        cluster.owner(&stayed).await?.trim(),
        format!("alpha {}", cluster.alpha)
    );
    let mut alpha = cluster.start("alpha", cluster.alpha, &[]).await?;
    let mut beta = cluster.start("beta", cluster.beta, &[]).await?;
    assert!(matches!(
        QuicSession::connect(
            &alpha_endpoint,
            cluster.alpha,
            NAME,
            moved,
            ClientId([3; 16])
        )
        .await,
        Err(QuicClientError::WrongNode)
    ));
    let beta_endpoint = endpoint(&cluster.certificate("beta")).await?;
    timeout(
        TIMEOUT,
        moving.reconnect(&beta_endpoint, cluster.beta, NAME),
    )
    .await??;
    timeout(
        TIMEOUT,
        staying.reconnect(&alpha_endpoint, cluster.alpha, NAME),
    )
    .await??;
    let post_move = moving.version().ok_or("missing migrated version")?;
    assert_eq!(post_move.0.0, pre_move.0.0 + 1);
    assert!(post_move.1 > pre_move.1);
    let snapshot = moving.snapshot().ok_or("missing migrated snapshot")?;
    assert_eq!(snapshot.host, Some(mover));
    assert_eq!(snapshot.queue[0].content.id, "move-0");
    assert_eq!(snapshot.timeline, before_transfer);
    assert_eq!(snapshot.state, PlaybackState::Playing);
    let snapshot = staying.snapshot().ok_or("missing resident snapshot")?;
    assert_eq!(snapshot.host, Some(resident));
    assert_eq!(snapshot.queue[0].content.id, "stay-0");
    timeout(TIMEOUT, async {
        while let Some(line) = lines.next_line().await? {
            if line.starts_with("reconnected=moved-room ") {
                return Ok(());
            }
        }
        Err::<(), Box<dyn Error>>("cluster client did not follow the new owner".into())
    })
    .await??;
    listening.kill().await?;
    stop(&mut alpha).await?;
    stop(&mut beta).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_reports_its_configured_udp_buffer_and_serves_a_room() -> TestResult {
    node_serves_a_room_with_udp_buffer(None).await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_serves_one_room_from_multiple_udp_receive_sockets() -> TestResult {
    node_serves_a_room_with_udp_buffer(Some(4)).await
}

async fn node_serves_a_room_with_udp_buffer(socket_count: Option<u8>) -> TestResult {
    let cluster = Cluster::new()?;
    success(cluster.rebalance(false).await?)?;
    let requested = 65_536;
    let reference = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    reference.set_recv_buffer_size(requested)?;
    let expected = reference.recv_buffer_size()?;
    let requested = requested.to_string();
    let count = socket_count.map(|count| count.to_string());
    let mut options = vec!["--udp-recv-buffer", &requested];
    if let Some(count) = &count {
        options.extend(["--udp-recv-sockets", count]);
    }
    let (mut server, report) = cluster
        .start_with_report("alpha", cluster.alpha, &options)
        .await?;
    let applied: usize = report
        .split_whitespace()
        .find_map(|field| field.strip_prefix("udp_recv_buffer_bytes="))
        .ok_or("missing UDP receive buffer in node report")?
        .parse()?;
    assert_eq!(applied, expected, "{report}");
    if let Some(count) = socket_count {
        let expected = format!("udp_recv_sockets={count}");
        assert!(report.split_whitespace().any(|field| field == expected));
    }

    let room = RoomId("buffered".into());
    let host = endpoint(&cluster.certificate("alpha")).await?;
    let mut client =
        QuicSession::connect(&host, cluster.alpha, NAME, room.clone(), ClientId([12; 16])).await?;
    fill(&mut client, "buffered", 1).await?;
    let guest = endpoint(&cluster.certificate("alpha")).await?;
    let guest = QuicSession::connect(&guest, cluster.alpha, NAME, room, ClientId([13; 16])).await?;
    let snapshot = guest
        .snapshot()
        .ok_or("guest is missing its room snapshot")?;
    assert_eq!(snapshot.queue.len(), 1);
    stop(&mut server).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_room_releases_its_actor_slot() -> TestResult {
    let cluster = Cluster::new()?;
    success(cluster.rebalance(false).await?)?;
    let metrics = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let mut server = cluster
        .start(
            "alpha",
            cluster.alpha,
            &["--max-rooms", "1", "--metrics-addr", &metrics.to_string()],
        )
        .await?;
    let endpoint = endpoint(&cluster.certificate("alpha")).await?;
    let first = QuicSession::connect(
        &endpoint,
        cluster.alpha,
        NAME,
        RoomId("first".into()),
        ClientId([4; 16]),
    )
    .await?;
    let join_other = || {
        QuicSession::connect(
            &endpoint,
            cluster.alpha,
            NAME,
            RoomId("second".into()),
            ClientId([5; 16]),
        )
    };
    assert!(matches!(
        join_other().await,
        Err(QuicClientError::AdmissionRateLimited)
    ));
    drop(first);
    let second = timeout(TIMEOUT, async {
        loop {
            match join_other().await {
                Err(QuicClientError::AdmissionRateLimited) => {
                    tokio::time::sleep(Duration::from_millis(100)).await
                }
                result => break result,
            }
        }
    })
    .await??;
    assert_eq!(
        second.snapshot().map(|room| room.room.0.as_str()),
        Some("second")
    );
    let scrape = timeout(TIMEOUT, async {
        let mut stream = TcpStream::connect(metrics).await?;
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await?;
        Ok::<_, std::io::Error>(response)
    })
    .await??;
    assert!(scrape.starts_with("HTTP/1.1 200 "), "{scrape}");
    assert!(
        !scrape.contains("room=\"first\"") && !scrape.contains("room=\"second\""),
        "rooms without drift samples exported metrics:\n{scrape}"
    );
    stop(&mut server).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_corrupt_room_does_not_stop_healthy_rooms_on_its_node() -> TestResult {
    let cluster = Cluster::new()?;
    success(cluster.rebalance(false).await?)?;
    let catalog = cluster.catalog();
    let routing = std::fs::read_to_string(catalog.join("routing.conf"))?;
    let generation = routing
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("# listenmesh generation "))
        .ok_or("missing test generation")?;
    {
        const RECORDS: redb::TableDefinition<'_, &str, &[u8]> =
            redb::TableDefinition::new("rooms-v1");
        let database =
            redb::Database::open(catalog.join(generation).join("node-alpha/rooms.redb"))?;
        let write = database.begin_write()?;
        write
            .open_table(RECORDS)?
            .insert("damaged", &[0xff_u8][..])?;
        write.commit()?;
    }

    let mut server = cluster.start("alpha", cluster.alpha, &[]).await?;
    let endpoint = endpoint(&cluster.certificate("alpha")).await?;
    let mut healthy = QuicSession::connect(
        &endpoint,
        cluster.alpha,
        NAME,
        RoomId("healthy".into()),
        ClientId([6; 16]),
    )
    .await?;
    fill(&mut healthy, "healthy", 1).await?;
    assert!(matches!(
        QuicSession::connect(
            &endpoint,
            cluster.alpha,
            NAME,
            RoomId("damaged".into()),
            ClientId([7; 16])
        )
        .await,
        Err(QuicClientError::RoomUnavailable)
    ));
    fill(&mut healthy, "still-healthy", 2).await?;
    assert!(healthy.snapshot().is_some_and(|room| {
        room.queue
            .iter()
            .any(|track| track.content.id == "still-healthy-0")
    }));
    stop(&mut server).await?;
    Ok(())
}
