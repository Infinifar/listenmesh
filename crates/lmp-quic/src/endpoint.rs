use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::num::{NonZeroU8, NonZeroUsize};
use std::sync::Arc;

use quinn::crypto::rustls::{
    HandshakeData, NoInitialCipherSuite, QuicClientConfig, QuicServerConfig,
};
use quinn::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use quinn::{Connection, Endpoint, EndpointConfig, ServerConfig, TransportConfig, rustls};
use socket2::{Domain, Protocol, Socket, Type};

use crate::receive_sockets::ReceiveSockets;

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
    /// The operating system could not apply or report the requested UDP buffer.
    #[error("could not configure UDP receive buffer ({requested} bytes): {source}")]
    UdpReceiveBuffer {
        /// The requested size in bytes.
        requested: usize,
        /// The socket error or size validation failure.
        #[source]
        source: io::Error,
    },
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
    Ok(Endpoint::server(server_config(cert, key)?, bind)?)
}

/// Binds a server endpoint with a requested kernel UDP receive buffer in bytes.
///
/// Returns the endpoint and the actual size reported by the socket. The operating
/// system can apply a limit or account for additional buffer overhead.
///
/// # Errors
/// Returns an error if the credentials are invalid, the requested size exceeds
/// the socket option's signed integer range, or the endpoint cannot be configured.
pub fn server_endpoint_with_udp_recv_buffer(
    bind: SocketAddr,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    requested: NonZeroUsize,
) -> Result<(Endpoint, usize), EndpointError> {
    server_endpoint_with_udp_recv_sockets(bind, cert, key, NonZeroU8::MIN, Some(requested))
}

/// Binds one QUIC endpoint with the specified number of UDP receive sockets.
///
/// Linux distributes incoming datagrams across sockets bound to the same
/// address. The endpoint owns all connections regardless of the receiving socket.
/// Returns the smallest receive buffer actually allocated to any of its sockets.
/// With no requested buffer size, each socket uses the system default.
/// # Errors
/// Returns an error if the credentials or buffers are invalid, binding fails,
/// or more than one socket is requested on a platform other than Linux.
pub fn server_endpoint_with_udp_recv_sockets(
    bind: SocketAddr,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    count: NonZeroU8,
    requested: Option<NonZeroUsize>,
) -> Result<(Endpoint, usize), EndpointError> {
    let requested = requested.map(NonZeroUsize::get);
    if let Some(requested) = requested {
        validate_udp_receive_buffer(requested)?;
    }
    let config = server_config(cert, key)?;
    let runtime =
        quinn::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
    let shared = count > NonZeroU8::MIN;
    let (primary, mut effective) = bind_receive_socket(bind, requested, shared)?;
    let endpoint = if shared {
        let address = primary.local_addr()?;
        let primary = runtime.wrap_udp_socket(primary)?;
        let mut others = Vec::with_capacity(usize::from(count.get() - 1));
        for _ in 1..count.get() {
            let (socket, size) = bind_receive_socket(address, requested, true)?;
            effective = effective.min(size);
            others.push(runtime.wrap_udp_socket(socket)?);
        }
        Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            Some(config),
            Arc::new(ReceiveSockets::new(primary, others)),
            runtime,
        )?
    } else {
        Endpoint::new(EndpointConfig::default(), Some(config), primary, runtime)?
    };
    Ok((endpoint, effective))
}

fn bind_receive_socket(
    bind: SocketAddr,
    requested: Option<usize>,
    shared: bool,
) -> Result<(UdpSocket, usize), EndpointError> {
    let socket = Socket::new(Domain::for_address(bind), Type::DGRAM, Some(Protocol::UDP))?;
    if shared {
        #[cfg(target_os = "linux")]
        socket.set_reuse_port(true)?;
        #[cfg(not(target_os = "linux"))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "multiple UDP receive sockets require Linux",
        )
        .into());
    }
    let effective = if let Some(requested) = requested {
        set_udp_receive_buffer(&socket, requested)?
    } else {
        socket.recv_buffer_size()?
    };
    socket.bind(&bind.into())?;
    Ok((socket.into(), effective))
}

fn validate_udp_receive_buffer(requested: usize) -> Result<(), EndpointError> {
    i32::try_from(requested)
        .map(|_| ())
        .map_err(|_| EndpointError::UdpReceiveBuffer {
            requested,
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "size exceeds socket option range",
            ),
        })
}

fn set_udp_receive_buffer(socket: &Socket, requested: usize) -> Result<usize, EndpointError> {
    socket
        .set_recv_buffer_size(requested)
        .and_then(|()| socket.recv_buffer_size())
        .map_err(|source| EndpointError::UdpReceiveBuffer { requested, source })
}

fn server_config(
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> Result<ServerConfig, EndpointError> {
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    let mut transport = transport_config(1);
    // Each native peer carries control frames and clock probes. A one-datagram
    // transmit avoids reserving a segmentation batch for every connection.
    transport.enable_segmentation_offload(false);
    config.transport_config(Arc::new(transport));
    Ok(config)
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
    let config = client_config(trusted_certificate)?;
    let mut endpoint = Endpoint::client(bind)?;
    endpoint.set_default_client_config(config);
    Ok(endpoint)
}

/// Binds a client endpoint with an explicitly trusted certificate and UDP receive buffer.
/// Returns the endpoint and the effective socket buffer size in bytes, which the
/// operating system can adjust.
/// # Errors
/// Returns an error if the certificate is invalid, the requested size exceeds
/// the socket option's signed integer range, or the endpoint cannot be configured.
pub fn client_endpoint_with_udp_recv_buffer(
    bind: SocketAddr,
    trusted_certificate: CertificateDer<'static>,
    requested: NonZeroUsize,
) -> Result<(Endpoint, usize), EndpointError> {
    validate_udp_receive_buffer(requested.get())?;
    let config = client_config(trusted_certificate)?;
    let socket = Socket::new(Domain::for_address(bind), Type::DGRAM, Some(Protocol::UDP))?;
    if bind.is_ipv6() {
        // Quinn's default client also makes a best-effort dual-stack bind.
        let _ = socket.set_only_v6(false);
    }
    let effective = set_udp_receive_buffer(&socket, requested.get())?;
    socket.bind(&bind.into())?;
    let runtime =
        quinn::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
    let mut endpoint = Endpoint::new(EndpointConfig::default(), None, socket.into(), runtime)?;
    endpoint.set_default_client_config(config);
    Ok((endpoint, effective))
}

fn client_config(
    trusted_certificate: CertificateDer<'static>,
) -> Result<quinn::ClientConfig, EndpointError> {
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
    config.transport_config(Arc::new(transport_config(0)));
    Ok(config)
}

fn transport_config(peer_bidi_streams: u8) -> TransportConfig {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_bidi_streams(peer_bidi_streams.into())
        .max_concurrent_uni_streams(0_u8.into())
        .datagram_receive_buffer_size(Some(PROBE_DATAGRAM_BUFFER_BYTES))
        .datagram_send_buffer_size(PROBE_DATAGRAM_BUFFER_BYTES);
    config
}
