use crate::{
    config::EndpointConfig, connection::Connection, crypto::CertKey, ConnectionOrigin, KnownPeers,
    PeerId, Result,
};
use std::sync::Arc;
use std::time::Duration;
use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::RwLock,
    task::{Context, Poll},
};
use tap::Pipe;
use tokio::time::timeout;
use tracing::{trace, warn};

/// A QUIC endpoint.
///
/// An endpoint corresponds to a single UDP socket, may host many connections, and may act as both
/// client and server for different connections.
#[derive(Debug)]
pub(crate) struct Endpoint {
    inner: quinn::Endpoint,
    local_addr: RwLock<SocketAddr>,
    config: EndpointConfig,
}

impl Endpoint {
    pub fn new(config: EndpointConfig, socket: std::net::UdpSocket) -> Result<Self> {
        let local_addr = socket.local_addr()?.pipe(RwLock::new);
        let server_config = config.server_config().clone();
        let endpoint = quinn::Endpoint::new(
            config.quinn_endpoint_config(),
            Some(server_config),
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;

        let endpoint = Self {
            inner: endpoint,
            local_addr,
            config,
        };

        Ok(endpoint)
    }

    #[cfg(test)]
    fn new_with_address<A: Into<crate::types::Address>>(
        config: EndpointConfig,
        addr: A,
    ) -> Result<Self> {
        let socket = std::net::UdpSocket::bind(addr.into())?;
        Self::new(config, socket)
    }

    #[cfg(test)]
    pub fn connect(&self, address: SocketAddr) -> Result<Connecting> {
        self.connect_with_client_config(self.config.client_config().clone(), address)
    }

    /// `peer_id_cert_only` keeps the cert of our separate key back, for a peer that refused it.
    pub fn connect_with_expected_peer_id(
        &self,
        address: SocketAddr,
        peer_id: PeerId,
        peer_id_cert_only: bool,
    ) -> Result<Connecting> {
        let config = self
            .config
            .client_config_with_expected_server_identity(peer_id, peer_id_cert_only);
        self.connect_with_client_config(config, address)
    }

    /// Dials `address` without an expected peer. We list the scheme of separate keys once any
    /// peer has one on record, so a peer we have no record for may still show the cert of its
    /// own separate key, which no record here ties to a peer. Then dial again listing only the
    /// scheme of the PeerId key.
    pub(crate) async fn connect_unpinned(
        &self,
        address: SocketAddr,
        peer_id_cert_only: bool,
    ) -> Result<Connection> {
        let origin = ConnectionOrigin::Outbound;
        let config = self
            .config
            .client_config_for_unknown_peer(peer_id_cert_only);
        let connection = self
            .inner
            .connect_with(config, address, self.config.server_name())?
            .await
            .map_err(|e| anyhow::anyhow!("failed establishing {origin} connection: {e}"))?;

        let cert_key = Connection::try_cert_key(&connection)?;
        if matches!(cert_key, CertKey::PeerId(_))
            || self.known_peers().peer_id_for(&cert_key).is_ok()
        {
            return Connection::new(connection, origin, self.known_peers());
        }
        connection.close(0u32.into(), b"no record for this key");
        let config = self.config.client_config_for_peer_id_key(peer_id_cert_only);
        self.connect_with_client_config(config, address)?.await
    }

    fn connect_with_client_config(
        &self,
        config: quinn::ClientConfig,
        address: SocketAddr,
    ) -> Result<Connecting> {
        self.inner
            .connect_with(config, address, self.config.server_name())
            .map_err(Into::into)
            .map(|connecting| Connecting::new_outbound(connecting, self.known_peers().clone()))
    }

    /// Open a probe connection that verifies `address` is reachable and the server's identity
    /// matches `peer_id`, without admitting the result as a peer.
    ///
    /// The TLS verifier checks against the records that the server's cert stands for `peer_id`.
    pub fn connect_for_probe(
        &self,
        address: SocketAddr,
        peer_id: PeerId,
    ) -> Result<quinn::Connecting> {
        let config = self.config.client_config_for_probe(peer_id);
        self.inner
            .connect_with(config, address, crate::crypto::PROBE_SERVER_NAME)
            .map_err(Into::into)
    }

    /// Returns the socket address that this Endpoint is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        *self.local_addr.read().unwrap()
    }

    pub fn peer_id(&self) -> PeerId {
        self.config().peer_id()
    }

    pub fn config(&self) -> &EndpointConfig {
        &self.config
    }

    /// Which peer a connection is with depends on its cert and these records.
    pub(crate) fn known_peers(&self) -> &KnownPeers {
        self.config.known_peers()
    }

    /// Close all of this endpoint's connections immediately and cease accepting new connections.
    pub fn close(&self) {
        trace!("Closing endpoint");
        self.inner.close(0_u32.into(), b"endpoint closed")
    }

    /// Wait for all connections on the endpoint to be cleanly shut down
    ///
    /// Waiting for this condition before exiting ensures that a good-faith effort is made to notify
    /// peers of recent connection closes, whereas exiting immediately could force them to wait out
    /// the idle timeout period.
    ///
    /// Does not proactively close existing connections or cause incoming connections to be
    /// rejected. Consider calling [`close()`] if that is desired.
    ///
    /// A max_timeout property should be provided to ensure that the method
    /// will only wait for the designated duration and exit if the limit has been reached.
    ///
    /// [`close()`]: Endpoint::close
    pub async fn wait_idle(&self, max_timeout: Duration) {
        if timeout(max_timeout, self.inner.wait_idle()).await.is_err() {
            warn!(
                "Max timeout reached {}s while waiting for connections clean shutdown",
                max_timeout.as_secs_f64()
            );
        }
    }

    /// Switch to a new UDP socket
    ///
    /// Allows the endpoint's address to be updated live, affecting all active connections. Incoming
    /// connections and connections to servers unreachable from the new address will be lost.
    ///
    /// On error, the old UDP socket is retained.
    pub fn rebind(&self, socket: std::net::UdpSocket) -> std::io::Result<()> {
        let local_addr = socket.local_addr()?;
        self.inner.rebind(socket)?;
        *self.local_addr.write().unwrap() = local_addr;

        Ok(())
    }

    /// Get the next incoming connection attempt from a client
    ///
    /// Yields [`Connecting`] futures that must be `await`ed to obtain the final `Connection`, or
    /// `None` if the endpoint is [`close`](Self::close)d.
    pub(crate) fn accept(&self) -> Accept<'_> {
        Accept {
            inner: self.inner.accept(),
            known_peers: self.known_peers(),
        }
    }
}

pin_project_lite::pin_project! {
    /// Future produced by [`Endpoint::accept`]
    #[must_use = "futures/streams/sinks do nothing unless you `.await` or poll them"]
    pub(crate) struct Accept<'a> {
        #[pin]
        inner: quinn::Accept<'a>,
        known_peers: &'a KnownPeers,
    }
}

impl Future for Accept<'_> {
    type Output = Option<Incoming>;

    fn poll(self: Pin<&mut Self>, ctx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        this.inner.poll(ctx).map(|maybe_incoming| {
            maybe_incoming.map(|incoming| Incoming::new(incoming, this.known_peers.clone()))
        })
    }
}

/// An inbound connection attempt for which the server has not yet begun the TLS
/// handshake.
///
/// Yielded by [`Endpoint::accept`]. Admission decisions (source-address validation,
/// rate limiting) are made against this type before calling [`Incoming::accept`],
/// which is what begins the handshake.
#[derive(Debug)]
#[must_use = "an Incoming must be accepted, retried, or ignored"]
pub(crate) struct Incoming(quinn::Incoming, KnownPeers);

impl Incoming {
    pub(crate) fn new(inner: quinn::Incoming, known_peers: KnownPeers) -> Self {
        Self(inner, known_peers)
    }

    /// The remote peer's UDP socket address.
    pub(crate) fn remote_address(&self) -> SocketAddr {
        self.0.remote_address()
    }

    /// Whether the peer has proved it can receive traffic at `remote_address()`.
    pub(crate) fn remote_address_validated(&self) -> bool {
        self.0.remote_address_validated()
    }

    /// Ensure the peer's source address is validated before the handshake.
    ///
    /// If the address is already validated, returns the attempt so the caller can
    /// proceed. Otherwise sends a stateless Retry packet and consumes the attempt
    /// (returning `None`); the peer must re-initiate from a validated address.
    #[must_use = "a returned Incoming must be accepted or ignored"]
    pub(crate) fn validate_source(self) -> Option<Incoming> {
        if self.remote_address_validated() {
            return Some(self);
        }
        // The address is unvalidated, so a Retry is always legal here: quinn
        // guarantees may_retry() whenever the address is unvalidated.
        let _ = self.0.retry();
        None
    }

    /// Drop the attempt without sending any response packet.
    pub(crate) fn ignore(self) {
        self.0.ignore()
    }

    /// Begin the handshake for this connection.
    pub(crate) fn accept(self) -> Result<Connecting> {
        self.0
            .accept()
            .map_err(anyhow::Error::from)
            .map(|connecting| Connecting::new_inbound(connecting, self.1))
    }
}

#[derive(Debug)]
#[must_use = "futures/streams/sinks do nothing unless you `.await` or poll them"]
pub(crate) struct Connecting {
    inner: quinn::Connecting,
    origin: ConnectionOrigin,
    known_peers: KnownPeers,
}

impl Connecting {
    pub(crate) fn new(
        inner: quinn::Connecting,
        origin: ConnectionOrigin,
        known_peers: KnownPeers,
    ) -> Self {
        Self {
            inner,
            origin,
            known_peers,
        }
    }

    pub(crate) fn new_inbound(inner: quinn::Connecting, known_peers: KnownPeers) -> Self {
        Self::new(inner, ConnectionOrigin::Inbound, known_peers)
    }

    pub(crate) fn new_outbound(inner: quinn::Connecting, known_peers: KnownPeers) -> Self {
        Self::new(inner, ConnectionOrigin::Outbound, known_peers)
    }
}

impl Future for Connecting {
    type Output = Result<Connection>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        Pin::new(&mut self.inner).poll(cx).map(|result| {
            result
                .map_err(anyhow::Error::from)
                .and_then(|connection| Connection::new(connection, self.origin, &self.known_peers))
                .map_err(|e| anyhow::anyhow!("failed establishing {} connection: {e}", self.origin))
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use futures::{future::join, io::AsyncReadExt};
    use std::time::Duration;

    #[tokio::test]
    async fn basic_endpoint() -> Result<()> {
        let _guard = crate::init_tracing_for_testing();

        let msg = b"hello";
        let config_1 = EndpointConfig::random("test");
        let endpoint_1 = Endpoint::new_with_address(config_1, "localhost:0")?;
        let peer_id_1 = endpoint_1.config.peer_id();

        println!("1: {}", endpoint_1.local_addr());

        let config_2 = EndpointConfig::random("test");
        let endpoint_2 = Endpoint::new_with_address(config_2, "localhost:0")?;
        let peer_id_2 = endpoint_2.config.peer_id();
        let addr_2 = endpoint_2.local_addr();
        println!("2: {}", endpoint_2.local_addr());

        let peer_1 = async move {
            let connection = endpoint_1.connect(addr_2).unwrap().await.unwrap();
            assert_eq!(connection.peer_id(), peer_id_2);
            {
                let mut send_stream = connection.open_uni().await.unwrap();
                send_stream.write_all(msg).await.unwrap();
                send_stream.finish().unwrap();
                send_stream.stopped().await.unwrap();
            }
            endpoint_1.close();
            endpoint_1.inner.wait_idle().await;
            // Result::<()>::Ok(())
        };

        let peer_2 = async move {
            let connection = endpoint_2
                .accept()
                .await
                .unwrap()
                .accept()
                .unwrap()
                .await
                .unwrap();
            assert_eq!(connection.peer_id(), peer_id_1);

            let mut recv = connection.accept_uni().await.unwrap();
            let mut buf = Vec::new();
            AsyncReadExt::read_to_end(&mut recv, &mut buf)
                .await
                .unwrap();
            println!("from remote: {}", buf.escape_ascii());
            assert_eq!(buf, msg);
            endpoint_2.close();
            endpoint_2.inner.wait_idle().await;
            // Result::<()>::Ok(())
        };

        timeout(join(peer_1, peer_2)).await?;
        Ok(())
    }

    // Test to verify that multiple connections to the same endpoint can be open simultaneously.
    // While we don't currently allow for this, we may want to eventually enable/allow for it.
    #[tokio::test]
    async fn multiple_connections() -> Result<()> {
        let _guard = crate::init_tracing_for_testing();

        let msg = b"hello";
        let config_1 = EndpointConfig::random("test");
        let endpoint_1 = Endpoint::new_with_address(config_1, "localhost:0")?;
        let peer_id_1 = endpoint_1.config.peer_id();

        println!("1: {}", endpoint_1.local_addr());

        let config_2 = EndpointConfig::random("test");
        let endpoint_2 = Endpoint::new_with_address(config_2, "localhost:0")?;
        let peer_id_2 = endpoint_2.config.peer_id();
        let addr_2 = endpoint_2.local_addr();
        println!("2: {}", endpoint_2.local_addr());

        let peer_1 = async move {
            let connection_1 = endpoint_1.connect(addr_2).unwrap().await.unwrap();
            assert_eq!(connection_1.peer_id(), peer_id_2);
            let connection_2 = endpoint_1.connect(addr_2).unwrap().await.unwrap();
            assert_eq!(connection_2.peer_id(), peer_id_2);
            let req_1 = async {
                let mut send_stream = connection_2.open_uni().await.unwrap();
                send_stream.write_all(msg).await.unwrap();
                send_stream.finish().unwrap();
                send_stream.stopped().await.unwrap();
            };
            let req_2 = async {
                let mut send_stream = connection_1.open_uni().await.unwrap();
                send_stream.write_all(msg).await.unwrap();
                send_stream.finish().unwrap();
                send_stream.stopped().await.unwrap();
            };
            join(req_1, req_2).await;
            endpoint_1.close();
            endpoint_1.inner.wait_idle().await;
            // Result::<()>::Ok(())
        };

        let peer_2 = async move {
            let connection_1 = endpoint_2
                .accept()
                .await
                .unwrap()
                .accept()
                .unwrap()
                .await
                .unwrap();
            assert_eq!(connection_1.peer_id(), peer_id_1);

            let connection_2 = endpoint_2
                .accept()
                .await
                .unwrap()
                .accept()
                .unwrap()
                .await
                .unwrap();
            assert_eq!(connection_2.peer_id(), peer_id_1);
            assert_ne!(connection_1.stable_id(), connection_2.stable_id());

            println!("connection_1: {connection_1:#?}");
            println!("connection_2: {connection_2:#?}");

            let req_1 = async move {
                let mut recv = connection_1.accept_uni().await.unwrap();
                let mut buf = Vec::new();
                AsyncReadExt::read_to_end(&mut recv, &mut buf)
                    .await
                    .unwrap();
                println!("from remote: {}", buf.escape_ascii());
                assert_eq!(buf, msg);
            };
            let req_2 = async move {
                let mut recv = connection_2.accept_uni().await.unwrap();
                let mut buf = Vec::new();
                AsyncReadExt::read_to_end(&mut recv, &mut buf)
                    .await
                    .unwrap();
                println!("from remote: {}", buf.escape_ascii());
                assert_eq!(buf, msg);
            };

            join(req_1, req_2).await;
            endpoint_2.close();
            endpoint_2.inner.wait_idle().await;
            // Result::<()>::Ok(())
        };

        timeout(join(peer_1, peer_2)).await?;
        Ok(())
    }

    #[tokio::test]
    async fn peers_concurrently_finishing_uni_stream_before_accepting() -> Result<()> {
        let _guard = crate::init_tracing_for_testing();

        let msg = b"hello";
        let config_1 = EndpointConfig::random("test");
        let endpoint_1 = Endpoint::new_with_address(config_1, "localhost:0")?;

        let config_2 = EndpointConfig::random("test");
        let endpoint_2 = Endpoint::new_with_address(config_2, "localhost:0")?;
        let addr_2 = endpoint_2.local_addr();

        let (connection_1_to_2, connection_2_to_1) = timeout(join(
            async { endpoint_1.connect(addr_2).unwrap().await.unwrap() },
            async {
                endpoint_2
                    .accept()
                    .await
                    .unwrap()
                    .accept()
                    .unwrap()
                    .await
                    .unwrap()
            },
        ))
        .await
        .unwrap();

        // Send all the data
        {
            let mut send_stream = connection_1_to_2.open_uni().await.unwrap();
            send_stream.write_all(msg).await.unwrap();
            send_stream.finish().unwrap();
            send_stream.stopped().await.unwrap();
        }

        // Read it all
        {
            let mut recv = connection_2_to_1.accept_uni().await.unwrap();
            let mut buf = Vec::new();
            AsyncReadExt::read_to_end(&mut recv, &mut buf)
                .await
                .unwrap();
            assert_eq!(buf, msg);
        }

        Ok(())
    }

    async fn timeout<F: std::future::Future>(
        f: F,
    ) -> Result<F::Output, tokio::time::error::Elapsed> {
        tokio::time::timeout(Duration::from_millis(500), f).await
    }
}
