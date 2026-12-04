use tokio::process::Command;

pub(crate) fn lmp() -> Command {
    let executable =
        std::env::var_os("LISTENMESH_TEST_LMP").unwrap_or_else(|| env!("CARGO_BIN_EXE_lmp").into());
    let mut command = Command::new(executable);
    command.kill_on_drop(true);
    command
}
