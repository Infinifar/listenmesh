//! Exercise the capacity runner against a persistent, authenticated QUIC node.
#![cfg(unix)]

use std::error::Error;
use std::io;
use std::process::Output;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lmp_quic::{MembershipSecret, server_endpoint};
use lmp_server::quic::{NodeConfig, serve_node};
use lmp_server::room::RoomConfig;
use lmp_server::sharding::{ShardNode, Topology, rebalance};
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
const NAME: &str = "capacity.listenmesh.test";
const BUDGET: Duration = Duration::from_secs(15);

async fn run_capacity(
    max_members: usize,
    workers: &[(u32, &[&str])],
) -> TestResult<Vec<(Output, Option<String>)>> {
    let directory = tempfile::tempdir()?;
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let certificate = directory.path().join("node.der");
    let token_file = directory.path().join("join.token");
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
    let mut jobs = JoinSet::new();
    for (index, &(rooms, options)) in workers.iter().enumerate() {
        let samples = directory.path().join(format!("samples-{index}.csv"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_lmp-conformance"));
        command
            .kill_on_drop(true)
            .args(["capacity", &address.to_string(), NAME])
            .arg(&certificate)
            .arg(&token_file)
            .arg(rooms.to_string())
            .args([
                "3",
                "--parallel-rooms",
                "1",
                "--rounds",
                "2",
                "--round-ms",
                "353",
            ])
            .args(options)
            .arg("--samples")
            .arg(&samples);
        jobs.spawn(async move {
            let output = command.output().await?;
            let report = samples
                .exists()
                .then(|| std::fs::read_to_string(samples))
                .transpose()?;
            Ok::<_, io::Error>((output, report))
        });
    }
    let result = timeout(BUDGET, async {
        let mut results = Vec::with_capacity(workers.len());
        while let Some(completed) = jobs.join_next().await {
            results.push(completed??);
        }
        Ok::<_, Box<dyn Error + Send + Sync>>(results)
    })
    .await;
    drop(jobs);
    stop.send(()).map_err(|_| "node stopped prematurely")?;
    timeout(BUDGET, server).await???;
    result?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn measures_every_members_applied_control_update() -> TestResult {
    let (output, report) = run_capacity(3, &[(2, &[])])
        .await?
        .pop()
        .ok_or("missing generator result")?;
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
    assert_eq!(
        report.lines().next(),
        Some("node,certificate_sha256,start_unix_ns,round_ms,members,room,round,latency_ns")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_failure_cannot_report_a_capacity_result() -> TestResult {
    let (output, report) = run_capacity(2, &[(2, &[])])
        .await?
        .pop()
        .ok_or("missing generator result")?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!output.status.success());
    assert!(stderr.contains("admitting member 2"), "{stderr}");
    assert!(!stdout.contains("p99_ms="), "{stdout}");
    assert!(report.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_generators_use_the_same_global_room_slots() -> TestResult {
    let start_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 5;
    let start = start_at.to_string();
    let workers: &[(u32, &[&str])] = &[
        (2, &["--total-rooms", "5", "--start-at", &start]),
        (
            3,
            &[
                "--total-rooms",
                "5",
                "--first-room",
                "2",
                "--start-at",
                &start,
            ],
        ),
    ];
    let mut observations = Vec::new();
    for (output, report) in run_capacity(3, workers).await? {
        let stderr = String::from_utf8(output.stderr)?;
        assert!(
            output.status.success() || stderr.contains("measured P99 is at least 50 ms"),
            "{stderr}"
        );
        let report = report.ok_or("missing complete measurements")?;
        let mut rows = report.lines();
        assert!(
            rows.next()
                .is_some_and(|header| header.ends_with(",total_rooms,scheduled_unix_ns"))
        );
        for row in rows {
            let fields: Vec<_> = row.split(',').collect();
            assert_eq!(fields.len(), 10);
            assert_eq!(fields[2].parse::<u64>()?, start_at * 1_000_000_000);
            assert_eq!(fields[3], "353");
            assert_eq!(fields[4], "3");
            assert_eq!(fields[8], "5");
            observations.push((
                fields[5].parse::<u64>()?,
                fields[6].parse::<u64>()?,
                fields[9].parse::<u64>()?,
            ));
        }
    }
    observations.sort_unstable();
    let expected: Vec<_> = (0..5)
        .zip([0, 70, 141, 211, 282])
        .flat_map(|(room, slot)| {
            (0..2).map(move |round| {
                let time = start_at * 1_000_000_000 + (round * 353 + slot) * 1_000_000;
                (room, round, time)
            })
        })
        .collect();
    assert_eq!(observations, expected);
    Ok(())
}
