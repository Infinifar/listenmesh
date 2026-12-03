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
const ROUND_MS: u64 = 703;

async fn run_capacity(
    max_members: usize,
    workers: &[(u32, &[&str])],
) -> TestResult<Vec<(Output, Option<String>, SystemTime)>> {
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
            .args(["3", "--parallel-rooms", "1", "--rounds", "2", "--round-ms"])
            .arg(ROUND_MS.to_string())
            .args(options)
            .arg("--samples")
            .arg(&samples);
        jobs.spawn(async move {
            let output = command.output().await?;
            let finished_at = SystemTime::now();
            let report = samples
                .exists()
                .then(|| std::fs::read_to_string(samples))
                .transpose()?;
            Ok::<_, io::Error>((output, report, finished_at))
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
    let (output, report, _) = run_capacity(3, &[(2, &[])])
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
    let (output, report, _) = run_capacity(2, &[(2, &[])])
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
    let mut explicit_source_options = vec![
        "--total-rooms",
        "5",
        "--start-at",
        &start,
        "--source-ip",
        "127.0.0.1",
    ];
    if cfg!(target_os = "linux") {
        explicit_source_options.extend(["--source-ip", "127.0.0.2"]);
    }
    let workers: &[(u32, &[&str])] = &[
        (2, &explicit_source_options),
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
    let liveness_end =
        UNIX_EPOCH + Duration::from_secs(start_at + 7) + Duration::from_millis(2 * ROUND_MS);
    for (output, report, finished_at) in run_capacity(3, workers).await? {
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
        let mut last_room = 0;
        for row in rows {
            let fields: Vec<_> = row.split(',').collect();
            assert_eq!(fields.len(), 10);
            assert_eq!(fields[2].parse::<u64>()?, start_at * 1_000_000_000);
            assert_eq!(fields[3].parse::<u64>()?, ROUND_MS);
            assert_eq!(fields[4], "3");
            assert_eq!(fields[8], "5");
            let room = fields[5].parse::<u64>()?;
            last_room = last_room.max(room);
            observations.push((room, fields[6].parse::<u64>()?, fields[9].parse::<u64>()?));
        }
        let last_slot = Duration::from_millis(last_room * ROUND_MS / 5);
        assert!(
            finished_at + Duration::from_millis(30) >= liveness_end + last_slot,
            "the generator exited before its final room's global disconnect slot"
        );
    }
    observations.sort_unstable();
    let expected: Vec<_> = (0..5)
        .zip([0, 140, 281, 421, 562])
        .flat_map(|(room, slot)| {
            (0..2).map(move |round| {
                let time = start_at * 1_000_000_000 + (round * ROUND_MS + slot) * 1_000_000;
                (room, round, time)
            })
        })
        .collect();
    assert_eq!(observations, expected);
    Ok(())
}

#[tokio::test]
async fn rejects_ambiguous_or_unusable_source_options() -> TestResult {
    let ipv4 = "127.0.0.1:7443";
    let invalid_source =
        "--source-ip requires a concrete unicast IP in the destination's native address family";
    let conflicting_options = "cannot combine --source-ip and --loopback-sources";
    for (address, options, reason) in [
        (
            ipv4,
            &["--source-ip", "127.0.0.1", "--source-ip", "127.0.0.1"][..],
            "--source-ip addresses must be unique",
        ),
        (ipv4, &["--source-ip", "::1"][..], invalid_source),
        (ipv4, &["--source-ip", "0.0.0.0"][..], invalid_source),
        (ipv4, &["--source-ip", "224.0.0.1"][..], invalid_source),
        (
            ipv4,
            &["--source-ip", "255.255.255.255"][..],
            invalid_source,
        ),
        (
            "[::1]:7443",
            &["--source-ip", "::ffff:127.0.0.1"][..],
            invalid_source,
        ),
        (
            "[::ffff:127.0.0.1]:7443",
            &["--source-ip", "::1"][..],
            invalid_source,
        ),
        (
            ipv4,
            &["--source-ip", "127.0.0.1", "--loopback-sources", "1"][..],
            conflicting_options,
        ),
        (
            ipv4,
            &["--source-ip", "127.0.0.1", "--loopback-sources", "0"][..],
            conflicting_options,
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_lmp-conformance"))
            .args(["capacity", address, NAME, "cert", "token", "1", "1"])
            .args(options)
            .output()
            .await?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(!output.status.success());
        assert!(stderr.contains(reason), "{stderr}");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn outgoing_quic_connections_use_each_explicit_source() -> TestResult {
    let directory = tempfile::tempdir()?;
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let certificate = directory.path().join("node.der");
    let token_file = directory.path().join("join.token");
    std::fs::write(&certificate, tls.cert.der())?;
    std::fs::write(&token_file, [7; 32])?;
    let endpoint = server_endpoint(
        "127.0.0.1:0".parse()?,
        tls.cert.der().clone(),
        quinn::rustls::pki_types::PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let address = endpoint.local_addr()?.to_string();
    let mut generator = Command::new(env!("CARGO_BIN_EXE_lmp-conformance"))
        .kill_on_drop(true)
        .args(["capacity", &address, NAME])
        .arg(&certificate)
        .arg(&token_file)
        .args([
            "2",
            "1",
            "--source-ip",
            "127.0.0.2",
            "--source-ip",
            "127.0.0.3",
        ])
        .spawn()?;

    let mut sources = timeout(BUDGET, async {
        let first = endpoint.accept().await.ok_or("missing first connection")?;
        let second = endpoint.accept().await.ok_or("missing second connection")?;
        Ok::<_, Box<dyn Error + Send + Sync>>([
            first.remote_address().ip(),
            second.remote_address().ip(),
        ])
    })
    .await??;
    generator.kill().await?;
    sources.sort_unstable();
    assert_eq!(sources.map(|ip| ip.to_string()), ["127.0.0.2", "127.0.0.3"]);
    Ok(())
}
