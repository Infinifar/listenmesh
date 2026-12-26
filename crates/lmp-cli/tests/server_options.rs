//! Check the order of diagnostics from the CLI entry points.

use std::error::Error;
use std::time::Duration;

use tokio::time::timeout;

mod support;

const NATIVE: &[&str] = &["serve", "127.0.0.1:0", "room", "localhost", "cert.der"];
const JOIN: &[&str] = &["join", "127.0.0.1:0", "room", "localhost", "cert.der"];
const WEB: &[&str] = &[
    "serve-web",
    "127.0.0.1:0",
    "room",
    "https://localhost",
    "cert.pem",
    "key.pem",
];
const NODE: &[&str] = &[
    "serve-node",
    "127.0.0.1:0",
    "catalog",
    "node",
    "localhost",
    "cert.der",
];

#[tokio::test]
async fn commands_report_the_first_invalid_option() -> Result<(), Box<dyn Error>> {
    let cases = [
        (
            NATIVE,
            "--udp-recv-sockets 2 --max-rooms 3",
            "--udp-recv-sockets requires serve-node",
        ),
        (
            NATIVE,
            "--max-rooms 3 --udp-recv-sockets 2",
            "--max-rooms requires serve-node",
        ),
        (
            NATIVE,
            "--ws-only --unknown",
            "--ws-only requires serve-web",
        ),
        (
            NATIVE,
            "--unknown --ws-only",
            "unexpected server argument --unknown",
        ),
        (
            WEB,
            "--udp-recv-buffer bad --max-rooms 3",
            "--udp-recv-buffer requires serve-node",
        ),
        (WEB, "--max-rooms", "--max-rooms requires serve-node"),
        (
            NODE,
            "--state-dir state --ws-only",
            "serve-node uses its catalog directory for state",
        ),
        (
            NODE,
            "--ws-only --state-dir state",
            "--ws-only requires serve-web",
        ),
        (
            NODE,
            "--max-rooms bad --ws-only",
            "invalid digit found in string",
        ),
        (NODE, "--max-rooms", "missing --max-rooms"),
        (NATIVE, "--wss-bind bad", "--wss-bind requires serve-node"),
        (WEB, "--wss-key key.pem", "--wss-key requires serve-node"),
        (NODE, "--wss-origin --wss-key", "missing --wss-origin"),
        (
            NODE,
            "--wss-key first --wss-key second",
            "duplicate --wss-key",
        ),
        (
            NODE,
            "--wss-bind 127.0.0.1:0",
            "WSS requires --wss-bind, --wss-origin, --wss-cert and --wss-key",
        ),
        (
            NODE,
            "--wss-origin https://example --wss-key key --wss-cert cert",
            "WSS requires --wss-bind, --wss-origin, --wss-cert and --wss-key",
        ),
        (
            NODE,
            "--max-rooms --checkpoint-revs 3",
            "missing --max-rooms",
        ),
        (WEB, "--state-dir --ws-only", "missing --state-dir"),
        (
            NATIVE,
            "--join-token-file --state-dir state",
            "missing --join-token-file",
        ),
        (
            NATIVE,
            "--checkpoint-ms 1000",
            "checkpoint options require --state-dir",
        ),
        (
            NATIVE,
            "--checkpoint-ms 1000 --ws-only",
            "--ws-only requires serve-web",
        ),
        (WEB, "--ws-only", "serve-web requires --state-dir"),
        (JOIN, "--audio --track demo", "missing --audio"),
        (
            JOIN,
            "--seek-after 1 --seconds 3",
            "missing seek position in milliseconds",
        ),
    ];
    let work = tempfile::tempdir()?;
    for (command, flags, message) in cases {
        let output = timeout(
            Duration::from_secs(10),
            support::lmp()
                .current_dir(work.path())
                .args(command)
                .args(flags.split_ascii_whitespace())
                .output(),
        )
        .await??;
        let invocation = format!("{} {flags}", command[0]);
        assert_eq!(output.status.code(), Some(1), "{invocation}");
        assert!(output.stdout.is_empty(), "{invocation}");
        assert_eq!(
            String::from_utf8(output.stderr)?,
            format!("lmp: {message}\n"),
            "{invocation}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn invalid_unicode_is_a_cli_error() -> Result<(), Box<dyn Error>> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let output = support::lmp()
        .args(["join", "127.0.0.1:1", "room", "localhost"])
        .arg(OsStr::from_bytes(b"\xff.der"))
        .output()
        .await?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stderr)?,
        "lmp: arguments must be valid UTF-8\n"
    );
    Ok(())
}
