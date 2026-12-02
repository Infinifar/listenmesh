use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use quinn::crypto::rustls::{
    HandshakeData, NoInitialCipherSuite, QuicClientConfig, QuicServerConfig,
};
use quinn::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use quinn::{Connection, Endpoint, TransportConfig, rustls};

/// ALPN identifier for LMP wire version 0 with padded QUIC probes.
pub const ALPN: &[u8] = b"lmp/0.1";

const PROBE_DATAGRAM_BUFFER_BYTES: usize = 16 * 1024;

/// Reports whether a completed TLS handshake negotiated the LMP QUIC binding.
///
/// Check before using a connection. In particular, a peer may omit ALPN
/// entirely instead of negotiating the protocol configured on the endpoint.
#[must_use]
pub fn has_lmp_alpn(connection: &Connection) -> bool {
    connection
        .handshake_data()
        .and_then(|data| data.downcast::<HandshakeData>().ok())
        .is_some_and(|data| data.protocol.as_deref() == Some(ALPN))
}

/// The QUIC listener or connecting endpoint could not be configured.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EndpointError {
    /// The supplied TLS configuration or credential is invalid.
    #[error("invalid QUIC TLS configuration: {0}")]
    Tls(#[from] rustls::Error),
    /// TLS configuration lacks the cipher suite needed for QUIC initial packets.
    #[error("QUIC TLS configuration lacks the initial cipher suite: {0}")]
    InitialCipherSuite(#[from] NoInitialCipherSuite),
    /// Could not create an endpoint on the requested address.
    #[error("could not bind QUIC endpoint: {0}")]
    Bind(#[from] io::Error),
}

/// Binds an LMP server endpoint with the given certificate and private key.
///
/// The client opens the control stream. TLS authenticates the server; room
/// admission and client identities are handled by the session layer.
///
/// # Errors
/// Returns an error if the credentials are invalid or the UDP endpoint cannot
/// be created on the current Tokio runtime.
pub fn server_endpoint(
    bind: SocketAddr,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> Result<Endpoint, EndpointError> {
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let mut config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(transport_config(1));
    Ok(Endpoint::server(config, bind)?)
}

/// Binds an LMP client endpoint with a single explicitly trusted certificate.
///
/// The server name passed to `Endpoint::connect` is verified against the
/// peer's certificate using the configured trust anchor.
///
/// # Errors
/// Returns an error if the certificate is invalid or the UDP endpoint cannot
/// be created on the current Tokio runtime.
pub fn client_endpoint(
    bind: SocketAddr,
    trusted_certificate: CertificateDer<'static>,
) -> Result<Endpoint, EndpointError> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(trusted_certificate)?;
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(transport_config(0));
    let mut endpoint = Endpoint::client(bind)?;
    endpoint.set_default_client_config(config);
    Ok(endpoint)
}

fn transport_config(peer_bidi_streams: u8) -> Arc<TransportConfig> {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_bidi_streams(peer_bidi_streams.into())
        .max_concurrent_uni_streams(0_u8.into())
        .datagram_receive_buffer_size(Some(PROBE_DATAGRAM_BUFFER_BYTES))
        .datagram_send_buffer_size(PROBE_DATAGRAM_BUFFER_BYTES);
    Arc::new(config)
}
