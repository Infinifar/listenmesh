//! Loopback tests for control framing, probe datagrams and TLS checks.

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use lmp_core::codec::MAX_MESSAGE_SIZE;
use lmp_quic::{
    FrameError, FrameReader, client_endpoint, has_lmp_alpn, read_frame, server_endpoint,
    write_frame, write_shared_frame,
};
use quinn::rustls::pki_types::PrivatePkcs8KeyDer;
use quinn::{Connection, Endpoint, ReadExactError};

const TIMEOUT: Duration = Duration::from_secs(5);

async fn accept(endpoint: &Endpoint) -> Result<Connection, Box<dyn Error>> {
    let incoming = endpoint.accept().await.ok_or("listener closed")?;
    Ok(incoming.await?)
}

async fn loopback_pair() -> Result<(Connection, Connection), Box<dyn Error>> {
    let local: SocketAddr = "127.0.0.1:0".parse()?;
    let credential = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let cert = credential.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(credential.key_pair.serialize_der());
    let server = server_endpoint(local, cert.clone(), key.into())?;
    let client = client_endpoint(local, cert)?;
    let connecting = client.connect(server.local_addr()?, "localhost")?;
    let (client_conn, server_conn) =
        tokio::time::timeout(TIMEOUT, async { tokio::join!(connecting, accept(&server)) }).await?;
    let client_conn = client_conn?;
    let server_conn = server_conn?;
    assert!(has_lmp_alpn(&client_conn));
    assert!(has_lmp_alpn(&server_conn));
    Ok((client_conn, server_conn))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_stream_carries_multiple_frames_and_datagrams_stay_separate()
-> Result<(), Box<dyn Error>> {
    let (client, server) = loopback_pair().await?;
    tokio::time::timeout(TIMEOUT, async {
        let (mut send, _) = client.open_bi().await?;
        assert!(matches!(
            write_frame(&mut send, &[]).await,
            Err(FrameError::Empty)
        ));
        let oversized = vec![7; MAX_MESSAGE_SIZE + 1];
        assert!(matches!(
            write_frame(&mut send, &oversized).await,
            Err(FrameError::TooLarge { .. })
        ));
        write_frame(&mut send, b"first").await?;

        let (_, mut recv) = server.accept_bi().await?;
        assert_eq!(
            read_frame(&mut recv).await?.as_deref(),
            Some(b"first".as_slice())
        );
        client.send_datagram(b"probe".as_slice().into())?;
        assert_eq!(&server.read_datagram().await?[..], b"probe");
        let max_payload = vec![13; MAX_MESSAGE_SIZE];
        write_frame(&mut send, &max_payload).await?;
        write_frame(&mut send, b"last").await?;
        send.finish()?;
        assert_eq!(read_frame(&mut recv).await?, Some(max_payload));
        assert_eq!(
            read_frame(&mut recv).await?.as_deref(),
            Some(b"last".as_slice())
        );
        assert_eq!(read_frame(&mut recv).await?, None);
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn server_transmits_the_shared_control_frame_one_datagram_at_a_time()
-> Result<(), Box<dyn Error>> {
    let (client, server) = loopback_pair().await?;
    tokio::time::timeout(TIMEOUT, async {
        let (mut request, mut recv) = client.open_bi().await?;
        write_frame(&mut request, b"open").await?;
        request.finish()?;
        let (mut send, mut incoming) = server.accept_bi().await?;
        assert_eq!(
            read_frame(&mut incoming).await?.as_deref(),
            Some(b"open".as_slice())
        );
        assert!(matches!(
            write_shared_frame(&mut send, Arc::from([])).await,
            Err(FrameError::Empty)
        ));
        assert!(matches!(
            write_shared_frame(&mut send, vec![7; MAX_MESSAGE_SIZE + 1].into()).await,
            Err(FrameError::TooLarge { .. })
        ));

        let before_response = server.stats().udp_tx;
        let payload: Arc<[u8]> = vec![13; MAX_MESSAGE_SIZE].into();
        write_shared_frame(&mut send, Arc::clone(&payload)).await?;
        // The current-thread runtime cannot drive the peer until this task yields.
        assert_eq!(Arc::strong_count(&payload), 2);
        write_frame(&mut send, b"last").await?;
        send.finish()?;

        assert_eq!(read_frame(&mut recv).await?.as_deref(), Some(&*payload));
        assert_eq!(
            read_frame(&mut recv).await?.as_deref(),
            Some(b"last".as_slice())
        );
        assert_eq!(read_frame(&mut recv).await?, None);
        assert_eq!(send.stopped().await?, None);
        assert_eq!(Arc::strong_count(&payload), 1);
        let sent = server.stats().udp_tx;
        assert!(
            sent.datagrams - before_response.datagrams > 1,
            "the frame must span multiple datagrams"
        );
        assert_eq!(sent.datagrams, sent.ios);
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn frame_read_resumes_after_cancellation_in_the_prefix_or_payload()
-> Result<(), Box<dyn Error>> {
    let wire = b"\xc0\x00\x00\x00\x00\x00\x00\x05hello";
    for split in [1, 10] {
        let (client, server) = loopback_pair().await?;
        tokio::time::timeout(TIMEOUT, async {
            let (mut send, _) = client.open_bi().await?;
            send.write_all(&wire[..split]).await?;
            let (_, recv) = server.accept_bi().await?;
            let mut reader = FrameReader::new(recv);
            assert!(
                tokio::time::timeout(Duration::from_millis(20), reader.read())
                    .await
                    .is_err(),
                "a partial frame at byte {split} must wait for more input"
            );

            send.write_all(&wire[split..]).await?;
            write_frame(&mut send, b"next").await?;
            send.finish()?;
            assert_eq!(reader.read().await?.as_deref(), Some(b"hello".as_slice()));
            assert_eq!(reader.read().await?.as_deref(), Some(b"next".as_slice()));
            assert_eq!(reader.read().await?, None);
            assert!(reader.is_closed());
            Ok::<_, Box<dyn Error>>(())
        })
        .await??;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receiver_rejects_invalid_lengths_before_waiting_for_payload() -> Result<(), Box<dyn Error>>
{
    for (prefix, announced) in [
        (b"\x00".as_slice(), 0),
        (b"\x80\x04\x00\x01".as_slice(), 262_145),
        (
            b"\xff\xff\xff\xff\xff\xff\xff\xff".as_slice(),
            (1_u64 << 62) - 1,
        ),
    ] {
        let (client, server) = loopback_pair().await?;
        tokio::time::timeout(TIMEOUT, async {
            let (mut send, _) = client.open_bi().await?;
            send.write_all(prefix).await?;
            let (_, recv) = server.accept_bi().await?;
            let mut reader = FrameReader::new(recv);
            let error = reader.read().await;
            match announced {
                0 => assert!(matches!(error, Err(FrameError::Empty)), "{error:?}"),
                _ => assert!(
                    matches!(error, Err(FrameError::TooLarge { length }) if length == announced),
                    "{error:?}"
                ),
            }
            assert!(reader.is_closed());
            assert_eq!(reader.read().await?, None);
            Ok::<_, Box<dyn Error>>(())
        })
        .await??;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nonminimal_varints_are_valid_but_truncation_is_not_eof() -> Result<(), Box<dyn Error>> {
    for (wire, accepted) in [
        (b"\x40\x01\x2a".as_slice(), Some(42)),
        (b"\x40".as_slice(), None),
        (b"\x03\x2a".as_slice(), None),
    ] {
        let (client, server) = loopback_pair().await?;
        tokio::time::timeout(TIMEOUT, async {
            let (mut send, _) = client.open_bi().await?;
            send.write_all(wire).await?;
            send.finish()?;
            let (_, mut recv) = server.accept_bi().await?;
            match accepted {
                Some(byte) => {
                    assert_eq!(read_frame(&mut recv).await?, Some(vec![byte]));
                    assert_eq!(read_frame(&mut recv).await?, None);
                }
                None => assert!(matches!(
                    read_frame(&mut recv).await,
                    Err(FrameError::Read(ReadExactError::FinishedEarly(_)))
                )),
            }
            Ok::<_, Box<dyn Error>>(())
        })
        .await??;
    }
    Ok(())
}

#[tokio::test]
async fn rejects_an_untrusted_certificate_or_wrong_server_name() -> Result<(), Box<dyn Error>> {
    let local: SocketAddr = "127.0.0.1:0".parse()?;
    let credential = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let cert = credential.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(credential.key_pair.serialize_der());
    let server = server_endpoint(local, cert.clone(), key.into())?;
    let other = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    for (trust, name) in [
        (other.cert.der().clone(), "localhost"),
        (cert, "other.invalid"),
    ] {
        let client = client_endpoint(local, trust)?;
        let connecting = client.connect(server.local_addr()?, name)?;
        let (client_result, server_result) =
            tokio::time::timeout(TIMEOUT, async { tokio::join!(connecting, accept(&server)) })
                .await?;
        assert!(
            client_result.is_err(),
            "trusted an invalid TLS peer for {name}"
        );
        assert!(
            server_result.is_err(),
            "the server accepted the invalid handshake"
        );
    }
    Ok(())
}
