//! Run the LMP interoperability scenarios against server and client programs.
#![forbid(unsafe_code)]

#[cfg(unix)]
mod scenario;

#[cfg(unix)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> scenario::Result<()> {
    use std::io::{self, Write as _};
    use std::path::Path;

    const USAGE: &str = "Usage: lmp-conformance <server-executable> <client-executable>";
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [option] if option == "--help" || option == "-h" => {
            writeln!(io::stdout().lock(), "{USAGE}")?;
            Ok(())
        }
        [server, client] => scenario::run(Path::new(server), Path::new(client)).await,
        _ => Err(USAGE.into()),
    }
}

#[cfg(not(unix))]
fn main() -> Result<(), &'static str> {
    Err("the interoperability scenarios use Unix child process signals")
}
