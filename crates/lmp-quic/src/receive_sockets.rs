//! Drive several receive queues through Quinn's single endpoint socket interface.

use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};

#[derive(Debug)]
pub(super) struct ReceiveSockets {
    primary: Arc<dyn AsyncUdpSocket>,
    others: Vec<Arc<dyn AsyncUdpSocket>>,
    next: AtomicUsize,
    receive_segments: usize,
}

impl ReceiveSockets {
    pub(super) fn new(
        primary: Arc<dyn AsyncUdpSocket>,
        others: Vec<Arc<dyn AsyncUdpSocket>>,
    ) -> Self {
        let receive_segments = others
            .iter()
            .map(|socket| socket.max_receive_segments())
            .fold(primary.max_receive_segments(), usize::max);
        Self {
            primary,
            others,
            next: AtomicUsize::new(0),
            receive_segments,
        }
    }
}

impl AsyncUdpSocket for ReceiveSockets {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Arc::clone(&self.primary).create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        self.primary.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let start = self.next.load(Ordering::Relaxed);
        let count = self.others.len() + 1;
        let sockets = std::iter::once(&self.primary).chain(&self.others);
        // Quinn has one receive driver. Rotate after a batch so a busy queue
        // cannot keep the driver from polling another queue.
        for (index, socket) in sockets.enumerate().cycle().skip(start).take(count) {
            if let Poll::Ready(result) = socket.poll_recv(cx, bufs, meta) {
                self.next.store((index + 1) % count, Ordering::Relaxed);
                return Poll::Ready(result);
            }
        }
        Poll::Pending
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.primary.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.primary.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.receive_segments
    }

    fn may_fragment(&self) -> bool {
        self.primary.may_fragment()
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::future::poll_fn;
    use std::net::UdpSocket;
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn secondary_socket_wakes_an_idle_receiver() -> Result<(), Box<dyn Error>> {
        let runtime = quinn::default_runtime().ok_or("missing QUIC runtime")?;
        let primary = runtime.wrap_udp_socket(UdpSocket::bind("127.0.0.1:0")?)?;
        let secondary = runtime.wrap_udp_socket(UdpSocket::bind("127.0.0.1:0")?)?;
        let source = UdpSocket::bind("127.0.0.1:0")?;
        source.set_nonblocking(true)?;
        let mut send = Some((source, secondary.local_addr()?));
        let receiver = ReceiveSockets::new(primary, vec![secondary]);
        let mut bytes = [0; 128];
        let mut bufs = [IoSliceMut::new(&mut bytes)];
        let mut meta = [RecvMeta::default()];
        let received = tokio::time::timeout(
            Duration::from_secs(2),
            poll_fn(|cx| {
                let result = receiver.poll_recv(cx, &mut bufs, &mut meta);
                if result.is_pending()
                    && let Some((source, destination)) = send.take()
                {
                    source.send_to(b"probe", destination)?;
                }
                result
            }),
        )
        .await??;
        assert_eq!(received, 1);
        assert_eq!(&bytes[..meta[0].len], b"probe");
        Ok(())
    }
}
