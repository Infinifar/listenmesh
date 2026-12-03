//! Exercise the capacity runner against a persistent, authenticated QUIC node.
#![cfg(unix)]

use std::error::Error;
use std::io;
use std::process::Output;
use std::time::Duration;

use lmp_quic::{MembershipSecret, server_endpoint};
use lmp_server::quic::{NodeConfig, serve_node};
use lmp_server::room::RoomConfig;
use lmp_server::sharding::{ShardNode, Topology, rebalance};
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::time::timeout;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
const NAME: &str = "capacity.listenmesh.test";
const BUDGET: Duration = Duration::from_secs(15);

async fn run_capacity(max_members: usize) -> TestResult<(Output, Option<String>)> {
    let directory = tempfile::tempdir()?;
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let certificate = directory.path().join("node.der");
    let token_file = directory.path().join("join.token");
    let samples = directory.path().join("samples.csv");
    let token = [7; 32];
    std::fs::write(&certificate, tls.cert.der())?;
    std::fs::write(&token_file, token)?;
    let endpoint = server_endpoint(
        "127.0.0.1:0".parse()?,
        tls.cert.der().clone(),
        quinn::rustls::pki_types::PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let address = endpoint.local_addr()?;
    let catalog = directory.path().join("catalog");
    rebalance(&catalog, &Topology::parse(&format!("bench {address}\n"))?)?;
    let node = ShardNode::open(&catalog, "bench")?;
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve_node(
        endpoint,
        node,
        NodeConfig {
            room: RoomConfig {
                max_members,
                join_token: Some(MembershipSecret::new(token)),
                ..RoomConfig::default()
            },
            ..NodeConfig::default()
        },
        async { stopped.await.map_err(io::Error::other) },
    ));
    let result = timeout(
        BUDGET,
        Command::new(env!("CARGO_BIN_EXE_lmp-conformance"))
            .kill_on_drop(true)
            .args(["capacity", &address.to_string(), NAME])
            .arg(certificate)
            .arg(token_file)
            .args([
                "2",
                "3",
                "--parallel-rooms",
                "1",
                "--rounds",
                "2",
                "--round-ms",
                "350",
            ])
            .arg("--samples")
            .arg(&samples)
            .output(),
    )
    .await;
    stop.send(()).map_err(|_| "node stopped prematurely")?;
    timeout(BUDGET, server).await???;
    let report = samples
        .exists()
        .then(|| std::fs::read_to_string(samples))
        .transpose()?;
    Ok((result??, report))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn measures_every_members_applied_control_update() -> TestResult {
    let (output, report) = run_capacity(3).await?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        output.status.success() || stderr.contains("measured P99 is at least 50 ms"),
        "{stderr}"
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains("rooms=2 members_per_room=3 connected=6"),
        "{stdout}"
    );
    assert!(stdout.contains("parallel_rooms=1 "), "{stdout}");
    assert!(stdout.contains("intents=4 receipts=12"), "{stdout}");
    assert!(stdout.contains("p99_ms="), "{stdout}");
    let report = report.ok_or("missing complete measurements")?;
    assert_eq!(report.lines().count(), 5);
    assert!(report.starts_with("node,certificate_sha256,start_unix_ns,"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_failure_cannot_report_a_capacity_result() -> TestResult {
    let (output, report) = run_capacity(2).await?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!output.status.success());
    assert!(stderr.contains("admitting member 2"), "{stderr}");
    assert!(!stdout.contains("p99_ms="), "{stdout}");
    assert!(report.is_none());
    Ok(())
}
