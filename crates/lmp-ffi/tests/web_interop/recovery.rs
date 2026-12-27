//! Planned restart drill against an explicitly supplied Linux CLI binary.

use std::fs::{self, File};
use std::io::Write as _;
use std::path::Path;
use std::process::{Child, Command};
use std::time::Instant;

use futures_util::future::try_join_all;
use lmp_client::quic::QuicClientError;
use lmp_core::message::Snapshot;
use lmp_core::time::{Epoch, Rev};
use tokio::time::{sleep, timeout};
use tokio_rustls::rustls::pki_types::{CertificateDer, pem::PemObject as _};

use super::{
    ClientId, Content, Duration, Endpoint, MembershipSecret, ORIGIN, Peer, PlaybackState,
    PlaybackTarget, QuicSession, RoomId, Session, SocketAddr, TOKEN, TestResult, Topology,
    connector, rebalance,
};

const ROOMS: u8 = 4;
const NAME: &str = "localhost";
const LOOPBACK: &str = "127.0.0.1:0";

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        // Limit cleanup to the child created for this run, even after a failed assertion.
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

impl Service {
    async fn start(
        root: &Path,
        udp: SocketAddr,
        tcp: [SocketAddr; 2],
        admission: &[&str],
    ) -> TestResult<(Self, [Endpoint; 2])> {
        let cli =
            fs::canonicalize(std::env::var_os("LMP_RECOVERY_CLI").ok_or("set LMP_RECOVERY_CLI")?)?;
        let log = root.join("server.log");
        let mut server = Self(
            Command::new(cli)
                .current_dir(root)
                .arg("serve-node")
                .arg(udp.to_string())
                .args(["catalog", "alpha", NAME, "native.der", "--wss-bind"])
                .arg(tcp[0].to_string())
                .arg("--wss-bind")
                .arg(tcp[1].to_string())
                .args([
                    "--wss-origin",
                    ORIGIN,
                    "--wss-cert",
                    "room.pem",
                    "--wss-key",
                    "key.pem",
                    "--checkpoint-ms",
                    "60000",
                    "--checkpoint-revs",
                    "4096",
                ])
                .args(admission)
                .stdout(File::create(&log)?)
                .spawn()?,
        );
        loop {
            if let Some(status) = server.0.try_wait()? {
                return Err(format!("serve-node exited before ready: {status}").into());
            }
            let ready = fs::read_to_string(&log)?;
            if ready.ends_with('\n') {
                let (_, sockets) = ready
                    .trim()
                    .split_once(" wss=")
                    .ok_or("missing WSS endpoints")?;
                let (first, second) = sockets.split_once(',').ok_or("missing second entry")?;
                let connector = connector(CertificateDer::from_pem_file(root.join("room.pem"))?)?;
                let entries = [first.parse()?, second.parse()?].map(|address| Endpoint {
                    address,
                    connector: connector.clone(),
                });
                assert_ne!(entries[0].address, entries[1].address);
                return Ok((server, entries));
            }
            sleep(Duration::from_millis(5)).await;
        }
    }

    async fn stop(mut self) -> TestResult<Instant> {
        assert!(self.0.try_wait()?.is_none());
        assert!(
            Command::new("kill")
                .arg("-INT")
                .arg(self.0.id().to_string())
                .status()?
                .success()
        );
        loop {
            if let Some(status) = self.0.try_wait()? {
                assert!(
                    status.success(),
                    "serve-node did not stop cleanly: {status}"
                );
                return Ok(Instant::now());
            }
            sleep(Duration::from_millis(5)).await;
        }
    }
}

struct Room {
    host: Peer,
    guest: Peer,
    native: QuicSession,
    expected: Snapshot,
    version: (Epoch, Rev),
    controls_before: usize,
}

fn roster(snapshot: &Snapshot) -> Vec<ClientId> {
    let mut ids: Vec<_> = snapshot.members.iter().map(|m| m.client_id).collect();
    ids.sort();
    ids
}

async fn reach(native: &mut QuicSession, state: PlaybackState) -> TestResult {
    while native.playback_state() != Some(state) || native.position().is_none_or(|p| p.0 < 300) {
        native.drive().await?;
    }
    Ok(())
}

impl Room {
    async fn prepare(
        index: u8,
        mut host: Peer,
        mut guest: Peer,
        mut native: QuicSession,
        wss: &[Endpoint; 2],
    ) -> TestResult<Self> {
        for suffix in ["first", "next"] {
            guest.client.suggest(Content {
                provider: "opensubsonic:home".into(),
                id: format!("{index}-{suffix}"),
                duration_hint: None,
                fingerprint: None,
            })?;
        }
        let ready = |p: &Peer| -> TestResult<bool> {
            Ok(p.client
                .snapshot()?
                .is_some_and(|s| s.queue.len() == 2 && s.members.len() == 3))
        };
        let (a, b) = tokio::try_join!(
            host.drive(&wss[0], |p| Ok(ready(p)? && p.client.can_control()?)),
            guest.drive(&wss[1], ready),
        )?;
        assert_eq!((a, b), (None, None));
        host.client.play()?;
        let playing = |t: Option<&PlaybackTarget>| {
            t.is_some_and(|p| p.state == PlaybackState::Playing && p.position_ms >= 300)
        };
        tokio::try_join!(
            host.until(&wss[0], playing),
            guest.until(&wss[1], playing),
            reach(&mut native, PlaybackState::Playing)
        )?;
        if index.is_multiple_of(2) {
            host.client.pause()?;
            let paused =
                |t: Option<&PlaybackTarget>| t.is_some_and(|p| p.state == PlaybackState::Paused);
            tokio::try_join!(
                host.until(&wss[0], paused),
                guest.until(&wss[1], paused),
                reach(&mut native, PlaybackState::Paused)
            )?;
        }
        let expected = native.snapshot().ok_or("missing initial snapshot")?.clone();
        let version = native.version().ok_or("missing initial version")?;
        let members: Vec<_> = (0..3)
            .map(|role| ClientId([index * 3 + role; 16]))
            .collect();
        assert_eq!(roster(&expected), members);
        assert_eq!(expected.host, Some(members[0]));
        assert_eq!(expected.queue.len(), 2);
        assert_eq!(expected.queue[0].content.id, format!("{index}-first"));
        assert_eq!(expected.queue[1].content.id, format!("{index}-next"));
        assert_eq!(
            expected.state,
            if index.is_multiple_of(2) {
                PlaybackState::Paused
            } else {
                PlaybackState::Playing
            }
        );
        // Record the actual WSS sends before shutdown. No more commands are
        // requested during the drain, reconnect or observation window.
        assert_eq!(guest.controls, 2);
        assert_eq!(
            host.controls,
            1 + usize::from(expected.state == PlaybackState::Paused)
        );
        Ok(Self {
            controls_before: host.controls + guest.controls,
            host,
            guest,
            native,
            expected,
            version,
        })
    }

    async fn drain(&mut self) -> TestResult {
        tokio::try_join!(
            self.host.restart_notice(),
            self.guest.restart_notice(),
            async {
                loop {
                    match self.native.drive().await {
                        Ok(()) => {}
                        Err(QuicClientError::ServerRestarting) => {
                            return Ok::<_, Box<dyn std::error::Error>>(());
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        )?;
        Ok(())
    }

    fn verify(&mut self, start: Instant, before: u64) -> TestResult {
        let wanted = &self.expected;
        let actual = self.native.snapshot().ok_or("missing native snapshot")?;
        for state in [
            actual,
            &self.host.client.snapshot()?.ok_or("host missing")?,
            &self.guest.client.snapshot()?.ok_or("guest missing")?,
        ] {
            assert_eq!(state.room, wanted.room);
            assert_eq!(state.host, wanted.host);
            assert_eq!(roster(state), roster(wanted));
            assert_eq!(state.queue, wanted.queue);
            assert_eq!(state.queue_rev, wanted.queue_rev);
            assert_eq!(state.timeline, wanted.timeline);
            assert_eq!(state.state, wanted.state);
        }
        let (epoch, rev) = self.native.version().ok_or("missing recovered version")?;
        let (old_epoch, old_rev) = self.version;
        assert_eq!(epoch.0, old_epoch.0 + 1);
        assert!(rev > old_rev);
        assert_eq!((self.host.connection, self.guest.connection), (2, 2));
        assert!(self.host.client.can_control()? && !self.guest.client.can_control()?);
        let paused = wanted.state == PlaybackState::Paused;
        let replayed_controls = (self.host.controls + self.guest.controls)
            .checked_sub(self.controls_before)
            .ok_or("WSS send counter decreased")?;
        assert_eq!(replayed_controls, 0, "WSS control sent again after restart");

        let target = |peer: &Peer| -> TestResult<u64> {
            let playback = peer.player.borrow();
            let point = playback.as_ref().ok_or("missing resumed playback target")?;
            assert_eq!(point.state, wanted.state);
            assert_eq!(point.current, wanted.queue[0]);
            Ok(point.position_ms)
        };
        let positions = [
            target(&self.host)?,
            target(&self.guest)?,
            self.native.position().ok_or("lost QUIC playhead")?.0,
        ];
        let elapsed = u64::try_from(start.elapsed().as_millis())?;
        let expected = if paused { before } else { before + elapsed };
        let error = positions
            .map(|position| position.abs_diff(expected))
            .into_iter()
            .max()
            .ok_or("no samples")?;
        assert!(
            error <= if paused { 0 } else { 250 },
            "expected {expected} ms, got {positions:?}"
        );
        writeln!(
            std::io::stdout().lock(),
            "room={} state={:?} recovered_ms={elapsed} epoch={}->{} rev={}->{} host={} members=3 queue_entries=2 queue_rev={} timeline_rev={} replayed_controls={replayed_controls} before_ms={before} expected_ms={expected} host_ms={} guest_ms={} quic_ms={} max_error_ms={error}",
            wanted.room.0,
            wanted.state,
            old_epoch.0,
            epoch.0,
            old_rev.0,
            rev.0,
            wanted.host.ok_or("missing authority")?.0[0],
            wanted.queue_rev.0,
            wanted.timeline.rev.0,
            positions[0],
            positions[1],
            positions[2]
        )?;
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires LMP_RECOVERY_CLI and OpenSSL on Linux"]
async fn sigint_restart() -> TestResult {
    timeout(Duration::from_secs(60), drill()).await?
}

fn prepare_catalog(root: &Path) -> TestResult<SocketAddr> {
    let udp = std::net::UdpSocket::bind(LOOPBACK)?.local_addr()?;
    let topology = Topology::parse(&format!("alpha {udp}"))?;
    rebalance(&root.join("catalog"), &topology)?;
    assert!(
        Command::new("openssl")
            .current_dir(root)
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-addext",
                "subjectAltName=DNS:localhost",
                "-addext",
                "basicConstraints=critical,CA:FALSE",
                "-keyout",
                "key.pem",
                "-out",
                "room.pem",
            ])
            .status()?
            .success()
    );
    Ok(udp)
}

#[tokio::test]
#[ignore = "requires LMP_RECOVERY_CLI and OpenSSL on Linux"]
async fn scoped_room_tokens() -> TestResult {
    timeout(Duration::from_secs(30), verify_scope()).await?
}

async fn verify_scope() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let udp = prepare_catalog(root)?;
    let sockets = [LOOPBACK.parse()?; 2];
    let a = RoomId("friends".into());
    let b = RoomId("family".into());
    let id = ClientId([1; 16]);
    let other = [8_u8; 32];
    fs::write(root.join("a"), TOKEN)?;
    fs::write(root.join("b"), other)?;
    let (service, wss) = Service::start(
        root,
        udp,
        sockets,
        &[
            "--room-token-file",
            &a.0,
            "a",
            "--room-token-file",
            &b.0,
            "b",
        ],
    )
    .await?;
    let pin = CertificateDer::from(fs::read(root.join("native.der"))?);
    let endpoint = lmp_quic::client_endpoint(LOOPBACK.parse()?, pin)?;
    let mut first = Peer::new(&a, id)?;
    first.until(&wss[0], |_| true).await?;
    // The first room's token must fail before creating a second room.
    for denied in [&b, &RoomId("unlisted".into())] {
        let mut peer = Peer::new(denied, id)?;
        assert_eq!(peer.drive(&wss[1], |_| Ok(true)).await?, Some(1002));
    }
    let mut second = Peer::with_token(&b, id, Some(other.to_vec()))?;
    second.until(&wss[1], |_| true).await?;
    // Check an active actor too, over both transports.
    let mut denied = Peer::with_token(&a, ClientId([2; 16]), Some(other.to_vec()))?;
    assert_eq!(denied.drive(&wss[1], |_| Ok(true)).await?, Some(1002));
    let native = |key| {
        QuicSession::connect_session_with_token(
            &endpoint,
            udp,
            NAME,
            Session::new(b.clone(), ClientId([3; 16])),
            Some(MembershipSecret::new(key)),
        )
    };
    assert!(native(TOKEN).await.is_err());
    let member = native(other).await?;
    let joined = member.snapshot().ok_or("missing native membership")?;
    assert_eq!(joined.room, b);
    assert_eq!(joined.members.len(), 2);
    assert_eq!(joined.host, Some(id));
    drop(member);
    tokio::try_join!(
        service.stop(),
        first.restart_notice(),
        second.restart_notice()
    )?;

    // Excluding an existing room must also deny valid resumes, even though
    // the old catalog still has its checkpoint. Rotate the listed room's token.
    fs::write(root.join("b"), [9_u8; 32])?;
    let (next, entries) =
        Service::start(root, udp, sockets, &["--room-token-file", &b.0, "b"]).await?;
    assert_eq!(first.drive(&entries[1], |_| Ok(true)).await?, Some(1002));
    second.until(&entries[0], |_| true).await?;
    assert_eq!(
        second.client.snapshot()?.ok_or("lost membership")?.host,
        Some(id)
    );
    let mut expired = Peer::with_token(&b, ClientId([4; 16]), Some(other.to_vec()))?;
    assert_eq!(expired.drive(&entries[0], |_| Ok(true)).await?, Some(1002));
    let mut guest = Peer::with_token(&b, ClientId([4; 16]), Some(vec![9; 32]))?;
    guest.until(&entries[1], |_| true).await?;
    next.stop().await?;
    Ok(())
}

async fn drill() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let udp = prepare_catalog(root)?;
    fs::write(root.join("token"), TOKEN)?;
    let admission = &["--join-token-file", "token"];
    let (service, wss) = Service::start(root, udp, [LOOPBACK.parse()?; 2], admission).await?;
    let pin = CertificateDer::from(fs::read(root.join("native.der"))?);
    let endpoint = lmp_quic::client_endpoint(LOOPBACK.parse()?, pin)?;
    let mut rooms = Vec::new();
    for index in 0..ROOMS {
        let room = RoomId(format!("recovery-{index}"));
        let id = |role| ClientId([index * 3 + role; 16]);
        let mut host = Peer::new(&room, id(0))?;
        host.until(&wss[0], |_| true).await?;
        let mut guest = Peer::new(&room, id(1))?;
        guest.until(&wss[1], |_| true).await?;
        let native = QuicSession::connect_session_with_token(
            &endpoint,
            udp,
            NAME,
            Session::new(room, id(2)),
            Some(MembershipSecret::new(TOKEN)),
        )
        .await?;
        rooms.push(Room::prepare(index, host, guest, native, &wss).await?);
    }
    let before = rooms
        .iter_mut()
        .map(|r| r.native.position().map(|p| p.0))
        .collect::<Option<Vec<_>>>()
        .ok_or("missing playhead before SIGINT")?;
    let start = Instant::now();
    let (stopped, _) = tokio::try_join!(
        service.stop(),
        try_join_all(rooms.iter_mut().map(Room::drain))
    )?;
    // Rotate only the fresh-join token. None of the 12 clients receives the
    // new value: losing a resume secret cannot silently pass as a fresh join.
    fs::write(root.join("token"), [9; 32])?;
    let (next, entries) =
        Service::start(root, udp, [wss[0].address, wss[1].address], admission).await?;
    assert_eq!(entries[0].address, wss[0].address);
    assert_eq!(entries[1].address, wss[1].address);
    let listening = start.elapsed();
    let wss = &entries;
    let native = &endpoint;
    try_join_all(
        rooms
            .iter_mut()
            .zip(before)
            .map(|(room, position)| async move {
                // Both WSS members switch TCP entries while retaining the same room.
                let target =
                    |t: Option<&PlaybackTarget>| t.is_some_and(|p| p.state == room.expected.state);
                tokio::try_join!(
                    room.host.until(&wss[1], target),
                    room.guest.until(&wss[0], target),
                    async {
                        room.native.reconnect(native, udp, NAME).await?;
                        Ok::<_, Box<dyn std::error::Error>>(())
                    }
                )?;
                // Let every client consume new probes and publish any accidental replay.
                let settle = Instant::now() + Duration::from_millis(150);
                tokio::try_join!(
                    room.host
                        .until(&wss[1], |t| target(t) && Instant::now() >= settle),
                    room.guest
                        .until(&wss[0], |t| target(t) && Instant::now() >= settle),
                    async {
                        let deadline = tokio::time::sleep_until(settle.into());
                        tokio::pin!(deadline);
                        loop {
                            tokio::select! {
                                () = &mut deadline => break,
                                update = room.native.drive() => update?,
                            }
                        }
                        Ok::<_, Box<dyn std::error::Error>>(())
                    }
                )?;
                room.verify(start, position)?;
                let mut denied = Peer::new(&room.expected.room, ClientId([255; 16]))?;
                assert_eq!(denied.drive(&wss[0], |_| Ok(true)).await?, Some(1002));
                Ok::<_, Box<dyn std::error::Error>>(())
            }),
    )
    .await?;
    writeln!(
        std::io::stdout().lock(),
        "rooms={ROOMS} resumed_members={} sigint_to_exit_ms={} sigint_to_listening_ms={} all_verified_ms={}",
        ROOMS * 3,
        stopped.duration_since(start).as_millis(),
        listening.as_millis(),
        start.elapsed().as_millis()
    )?;
    next.stop().await?;
    Ok(())
}
