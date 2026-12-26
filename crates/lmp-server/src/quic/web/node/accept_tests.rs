//! Linux loopback checks. Inject a real accept error on a private listener,
//! without changing process limits or exhausting any shared resource.

use std::error::Error;
use std::net::{Shutdown, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use lmp_client::quic::QuicSession;
use lmp_core::message::{ClientId, ClientMessage, Content, RoomId, Suggest};
use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit};
use quinn::rustls::{self, pki_types::PrivatePkcs8KeyDer};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::time::{Duration, Instant, sleep, timeout};
use tokio_rustls::TlsConnector;

use super::{ACCEPT_BACKOFF, ACCEPT_ERRORS, NodeListener};
use crate::quic::{NodeConfig, node::MAX_PENDING_NODE_HANDSHAKES, serve_node_with_wss};
use crate::sharding::{ShardNode, Topology, rebalance};

const NAME: &str = "localhost";
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[derive(Default)]
struct Counts {
    errors: Arc<AtomicU64>,
    refused_wss: Arc<AtomicU64>,
    refused_quic: Arc<AtomicU64>,
}

impl Recorder for Counts {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::noop()
    }
    fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::noop()
    }

    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        let Some(label) = key.labels().next() else {
            return Counter::noop();
        };
        let count = match (key.name(), label.key(), label.value()) {
            (ACCEPT_ERRORS, "listener", "0") => &self.errors,
            ("listenmesh_node_handshake_refusals_total", "transport", "wss") => &self.refused_wss,
            ("listenmesh_node_handshake_refusals_total", "transport", "quic") => &self.refused_quic,
            _ => return Counter::noop(),
        };
        Counter::from_arc(Arc::clone(count))
    }
}

struct Fixture {
    quic: quinn::Endpoint,
    node: SocketAddr,
    ports: Vec<SocketAddr>,
    first: socket2::Socket,
    tls: TlsConnector,
}

async fn run(check: impl AsyncFnOnce(Fixture, &Counts) -> TestResult) -> TestResult {
    let counts = Counts::default();
    let _guard = metrics::set_default_local_recorder(&counts);
    let directory = tempfile::tempdir()?;
    let bind = "127.0.0.1:0".parse()?;
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let key = || PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into();
    let cert = tls.cert.der();
    let endpoint = lmp_quic::server_endpoint(bind, cert.clone(), key())?;
    let node = endpoint.local_addr()?;
    rebalance(
        directory.path(),
        &Topology::parse(&format!("alpha {node}"))?,
    )?;
    let listener = NodeListener::bind(
        &[bind, bind],
        "https://player.example",
        vec![cert.clone()],
        key(),
    )
    .await?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.clone())?;
    let client = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let fixture = Fixture {
        quic: lmp_quic::client_endpoint(bind, cert.clone())?,
        node,
        ports: listener.local_addrs()?,
        first: socket2::SockRef::from(&listener.sockets[0].tcp).try_clone()?,
        tls: TlsConnector::from(Arc::new(client)),
    };
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve_node_with_wss(
        endpoint,
        ShardNode::open(directory.path(), "alpha")?,
        NodeConfig::default(),
        listener,
        async {
            let _ = stopped.await;
            Ok(())
        },
    ));
    let result = timeout(Duration::from_secs(8), check(fixture, &counts)).await;
    let _ = stop.send(());
    timeout(Duration::from_secs(5), server).await???;
    result?
}

async fn wait_for(counter: &AtomicU64, minimum: u64) {
    while counter.load(Ordering::Relaxed) < minimum {
        sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn failed_wss_port_does_not_stop_native_rooms_or_other_ports() -> TestResult {
    run(async |f, counts| {
        let room = RoomId("demo".into());
        let host_id = ClientId([1; 16]);
        let mut host = QuicSession::connect(&f.quic, f.node, NAME, room.clone(), host_id).await?;
        // Shutting down a duplicate wakes the original listener. On Linux
        // the descriptor remains open but subsequent accepts return EINVAL.
        let start = Instant::now();
        f.first.shutdown(Shutdown::Both)?;
        wait_for(&counts.errors, 1).await;
        host.send(ClientMessage::Suggest(Suggest {
            track: Content {
                provider: "local".into(),
                id: "song-42".into(),
                duration_hint: None,
                fingerprint: None,
            },
            client_seq: 1,
        }))
        .await?;
        while host.snapshot().is_none_or(|s| s.queue.is_empty()) {
            host.drive().await?;
        }
        let guest = QuicSession::connect(&f.quic, f.node, NAME, room, ClientId([2; 16])).await?;
        let state = guest.snapshot().ok_or("no room after accept error")?;
        assert_eq!(state.host, Some(host_id));
        assert_eq!(state.members.len(), 2);
        assert_eq!(state.queue[0].content.id, "song-42");

        let healthy = TcpStream::connect(f.ports[1]).await?;
        let _tls = f.tls.connect(NAME.try_into()?, healthy).await?;
        wait_for(&counts.errors, 2).await;
        let attempts = u128::from(counts.errors.load(Ordering::Relaxed));
        assert!(attempts <= 1 + start.elapsed().as_millis() / ACCEPT_BACKOFF.as_millis());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn pending_handshakes_share_one_limit_across_ports_and_transports() -> TestResult {
    run(async |f, counts| {
        // Hold unfinished TLS handshakes across both ports. No sockets leave loopback.
        let mut pending = Vec::new();
        for i in 0..=MAX_PENDING_NODE_HANDSHAKES {
            pending.push(TcpStream::connect(f.ports[i % 2]).await?);
        }
        wait_for(&counts.refused_wss, 1).await;
        assert!(f.quic.connect(f.node, NAME)?.await.is_err());
        assert_eq!(counts.refused_wss.load(Ordering::Relaxed), 1);
        assert_eq!(counts.refused_quic.load(Ordering::Relaxed), 1);
        assert_eq!(counts.errors.load(Ordering::Relaxed), 0);
        Ok(())
    })
    .await
}
