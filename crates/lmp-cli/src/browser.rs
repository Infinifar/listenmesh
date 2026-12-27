//! CLI entry point for browser-compatible listeners.

use std::error::Error;
use std::io::{self, Write as _};
use std::path::PathBuf;

use lmp_core::message::RoomId;
use lmp_server::quic::web::{self, Listener, WebConfig};
use lmp_server::room::RoomConfig;
use lmp_server::storage::RoomStore;
use quinn::rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject as _};

use super::{
    AppResult, ServerMode, export_metrics, read_join_token, server_options, server_shutdown, value,
};

pub(crate) fn read_tls(
    certificate: PathBuf,
    key: PathBuf,
) -> Result<
    (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>),
    quinn::rustls::pki_types::pem::Error,
> {
    let chain = CertificateDer::pem_file_iter(certificate)?.collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(key)?;
    Ok((chain, key))
}

pub(crate) async fn serve_command(mut args: impl Iterator<Item = String>) -> AppResult {
    let address = value(&mut args, "bind socket address")?.parse()?;
    let room = RoomId(value(&mut args, "room")?);
    let origin = value(&mut args, "browser origin")?;
    let certificate = PathBuf::from(value(&mut args, "certificate chain PEM")?);
    let key = PathBuf::from(value(&mut args, "private key PEM")?);
    let options = server_options(ServerMode::WebRoom, args)?;
    let directory = options.state_dir.ok_or("serve-web requires --state-dir")?;
    let shutdown = server_shutdown()?;
    let join_token = read_join_token(options.join_token_file.as_deref()).await?;
    let (chain, key, store) = tokio::task::spawn_blocking(move || {
        let (chain, key) = read_tls(certificate, key)?;
        Ok::<_, Box<dyn Error + Send + Sync>>((chain, key, RoomStore::open(directory)?))
    })
    .await?
    .map_err(|error| -> Box<dyn Error> { error })?;
    let listener = Listener::bind(
        WebConfig {
            address,
            room: room.clone(),
            origin,
            websocket_only: options.ws_only,
        },
        chain,
        key,
    )
    .await?;
    if let Some(address) = options.metrics_addr {
        export_metrics(address)?;
    }
    writeln!(
        io::stdout().lock(),
        "listening={} room={} websocket=true webtransport={}",
        listener.local_addr()?,
        room.0,
        !options.ws_only
    )?;
    let config = RoomConfig {
        join_token,
        ..RoomConfig::default()
    };
    web::serve(listener, config, store, options.policy, shutdown).await?;
    Ok(())
}
