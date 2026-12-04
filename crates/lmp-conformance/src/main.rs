//! Run the LMP interoperability scenarios against server and client programs.
#![forbid(unsafe_code)]

#[cfg(unix)]
mod capacity;
#[cfg(unix)]
mod scenario;

#[cfg(unix)]
fn main() -> scenario::Result<()> {
    use std::io::{self, Write as _};
    use std::path::Path;

    const USAGE: &str = "Usage: lmp-conformance <server-executable> <client-executable>\n\
                        Run lmp-conformance capacity --help for the capacity test.";
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [option] if option == "--help" || option == "-h" => {
            writeln!(io::stdout().lock(), "{USAGE}")?;
            Ok(())
        }
        [action, args @ ..] if action == "capacity" => capacity::run(args),
        [server, client] => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(scenario::run(Path::new(server), Path::new(client))),
        _ => Err(USAGE.into()),
    }
}

#[cfg(not(unix))]
fn main() -> Result<(), &'static str> {
    Err("the interoperability scenarios use Unix child process signals")
}
