use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::timeout;

use super::{IO_TIMEOUT, Result, require};

pub(super) struct Program {
    child: Child,
    stdout: Option<Lines<BufReader<ChildStdout>>>,
}

impl Program {
    pub(super) fn start(path: &Path, args: &[OsString]) -> Result<Self> {
        let mut child = Command::new(path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child.stdout.take().ok_or("missing program stdout")?;
        Ok(Self {
            child,
            stdout: Some(BufReader::new(stdout).lines()),
        })
    }

    pub(super) async fn line(
        &mut self,
        budget: Duration,
        description: &str,
        mut matches: impl FnMut(&str) -> bool,
    ) -> Result<String> {
        let stdout = self
            .stdout
            .as_mut()
            .ok_or("program stdout is already being drained")?;
        timeout(budget, async {
            let mut last = String::new();
            while let Some(line) = stdout.next_line().await? {
                if matches(&line) {
                    return Ok(line);
                }
                last = line;
            }
            Err(format!("process exited before {description}; last line {last:?}").into())
        })
        .await
        .map_err(|_| format!("timed out waiting for {description}"))?
    }

    pub(super) fn drain_stdout(&mut self) {
        if let Some(stdout) = self.stdout.take() {
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut stdout.into_inner(), &mut tokio::io::sink()).await;
            });
        }
    }

    pub(super) async fn terminate(&self) -> Result<()> {
        let pid = self.child.id().ok_or("server already exited")?;
        let status = timeout(
            IO_TIMEOUT,
            Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status(),
        )
        .await??;
        require(status.success(), "could not send SIGTERM to the server")
    }

    pub(super) async fn wait_success(&mut self) -> Result<()> {
        let status = timeout(IO_TIMEOUT, self.child.wait()).await??;
        require(status.success(), "server did not exit successfully")
    }
}
