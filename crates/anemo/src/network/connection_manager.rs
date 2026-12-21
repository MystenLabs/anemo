use super::inbound_rate_limit::InboundIpRateLimiter;
use super::request_handler::InboundRequestHandler;
use crate::{
    config::{Authentication, Config},
    connection::Connection,
    crypto::CertKey,
    endpoint::{Connecting, Endpoint, Incoming},
    types::{Address, DisconnectReason, PeerAffinity, PeerEvent, PeerInfo},
    AuthPublicKey, ConnectionOrigin, PeerId, Request, Response, Result,
};
use bytes::Bytes;
use std::{
    collections::{hash_map::Entry, HashMap},
    convert::Infallible,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
    time::Instant,
};
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    task::JoinSet,
};
use tower::util::BoxCloneService;
use tracing::{debug, info, instrument, trace, warn};

#[derive(Debug)]
pub enum ConnectionManagerRequest {
    ConnectRequest(Address, Option<PeerId>, oneshot::Sender<Result<PeerId>>),
    Shutdown(oneshot::Sender<()>),
}

struct ConnectingOutput {
    connecting_result: Result<Connection>,
    maybe_oneshot: Option<oneshot::Sender<Result<PeerId>>>,
    target_address: Option<Address>,
    target_peer_id: Option<PeerId>,
}

/// The active service responsible establishing new inbound and outbound connections.
pub(crate) struct ConnectionManager {
    config: Arc<Config>,

    endpoint: Arc<Endpoint>,

    /// Channel to receive external requests/commands for the connection manager to perform.
    ///
    /// The ConnectionManager will graceful shutdown once this channel is closed.
    mailbox: mpsc::Receiver<ConnectionManagerRequest>,

    /// Set of pending inbound and outbound connections.
    pending_connections: JoinSet<ConnectingOutput>,

    /// Handles to the request handlers for all current connections.
    connection_handlers: JoinSet<()>,

    /// A map of all the inflight attempts to establish outbound connections started internally due
    /// to a peer being configured as a KnownPeer, with the count of auth changes when each started.
    pending_dials: HashMap<PeerId, (oneshot::Receiver<Result<PeerId>>, u64)>,
    dial_backoff_states: HashMap<PeerId, DialBackoffState>,

    /// Per-source-IP rate limiter for admitting new inbound connections.
    /// `None` when inbound rate limiting is disabled.
    inbound_rate_limiter: Option<InboundIpRateLimiter>,

    active_peers: ActivePeers,
    known_peers: KnownPeers,

    service: BoxCloneService<Request<Bytes>, Response<Bytes>, Infallible>,
}

impl Drop for ConnectionManager {
    fn drop(&mut self) {
        self.endpoint.close()
    }
}

impl ConnectionManager {
    pub fn new(
        config: Arc<Config>,
        endpoint: Arc<Endpoint>,
        active_peers: ActivePeers,
        known_peers: KnownPeers,
        service: BoxCloneService<Request<Bytes>, Response<Bytes>, Infallible>,
    ) -> (Self, mpsc::Sender<ConnectionManagerRequest>) {
        let (sender, receiver) = mpsc::channel(config.connection_manager_channel_capacity());
        let inbound_rate_limiter = config.inbound_connection_rate_limit_per_ip().map(|rate| {
            InboundIpRateLimiter::new(rate, config.inbound_connection_rate_limit_burst_per_ip())
        });
        (
            Self {
                config,
                endpoint,
                mailbox: receiver,
                pending_connections: JoinSet::new(),
                connection_handlers: JoinSet::new(),
                pending_dials: HashMap::default(),
                dial_backoff_states: HashMap::default(),
                inbound_rate_limiter,
                active_peers,
                known_peers,
                service,
            },
            sender,
        )
    }

    // Note: A great deal of care is taken to ensure that all event handlers are non-asynchronous
    // and that the only "await" points are from the select macro picking which event to handle.
    // This ensures that the event loop is able to process events at a high speed reduce the chance
    // for building up a backlog of events to process.
    #[instrument(
        name = "connection-manager",
        skip(self),
        fields(peer = %self.endpoint.peer_id().short_display(4))
    )]
    pub async fn start(mut self) {
        info!("ConnectionManager started");

        // Add some jitter to the interval we perform connectivity checks in order to help reduce
        // the probability of simultaneous dials, especially in non-production environments where
        // most nodes are spun up around the same time.
        //
        // TODO maybe look into adding jitter directly onto the dials themselves so that dials are
        // more smeared out over time to avoid spiky load / thundering herd issues where all dial
        // requests happen around the same time.
        let jitter = std::time::Duration::from_millis(1_000).mul_f64(rand::random::<f64>());
        let mut interval =
            tokio::time::interval(self.config.connectivity_check_interval() + jitter);

        let mut shutdown_notifier = None;
        let auth_keys_changed = self.known_peers.auth_keys_changed.clone();

        loop {
            tokio::select! {
                now = interval.tick() => {
                    self.handle_connectivity_check(now.into_std(), false);
                }
                // Also redials the peers whose connections the new keys drop, not at the next
                // check. Which of two simultaneous dials survives does not depend on the keys,
                // so the one kept may be one they drop.
                () = auth_keys_changed.notified() => {
                    self.handle_connectivity_check(std::time::Instant::now(), true);
                }
                maybe_request = self.mailbox.recv() => {
                    // Once all handles to the ConnectionManager's mailbox have been dropped this
                    // will yield `None` and we can break out of the event loop and terminate the
                    // network
                    let request = if let Some(request) = maybe_request {
                        request
                    } else {
                        break;
                    };

                    match request {
                        ConnectionManagerRequest::ConnectRequest(address, peer_id, oneshot) => {
                            self.handle_connect_request(address, peer_id, oneshot);
                        }
                        ConnectionManagerRequest::Shutdown(oneshot) => {
                            shutdown_notifier = Some(oneshot);
                            break;
                        }
                    }
                }
                incoming = self.endpoint.accept() => {
                    if let Some(incoming) = incoming {
                        self.handle_incoming(incoming);
                    }
                },
                Some(connecting_output) = self.pending_connections.join_next() => {
                    match connecting_output {
                        Ok(out) => {
                            self.handle_connecting_result(out);
                        },
                        Err(e) => {
                            if e.is_cancelled() {
                                debug!("Pending connection cancelled");
                            } else if e.is_panic() {
                                std::panic::resume_unwind(e.into_panic());
                            }
                        },
                    }
                },
                Some(connection_handler_output) = self.connection_handlers.join_next() => {
                    // If a task panics, just propagate it
                    connection_handler_output.unwrap();
                },
            }
        }

        self.shutdown().await;

        if let Some(sender) = shutdown_notifier {
            let _ = sender.send(());
        }

        info!("ConnectionManager ended");
    }

    // Proceed through a graceful shutdown process that will leave the underlying socket
    // immediately re-bindable.
    async fn shutdown(mut self) {
        // Close the quinn endpoint. This starts the process of gracefully shutting down all
        // connections, notifying the remote side of the endpoint's closure.
        self.endpoint.close();

        // Terminate any in-progress pending connections
        self.pending_connections.shutdown().await;

        // Wait for all connection handlers to terminate
        while self.connection_handlers.join_next().await.is_some() {}
        // At this point we shouldn't have any active peers
        assert!(
            self.active_peers.inner().connections.is_empty(),
            "ActivePeers should be empty after all connection handlers have terminated"
        );

        // wait for the endpoint to be idle
        self.endpoint
            .wait_idle(self.config.shutdown_idle_timeout())
            .await;

        // This is a small hack in order to ensure that the underlying socket we're bound to is
        // dropped and immediately available to be rebound to once this function exits.
        // In essence we construct a new UdpSocket, bound on some ephemeral localhost port, and
        // swap it in for the socket the endpoint is currently bound to, causing it to be dropped
        // and freed.
        let socket = std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        self.endpoint.rebind(socket).unwrap();
        let socket = std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        self.endpoint.rebind(socket).unwrap();
    }

    /// This method adds an established connection with a peer to the map of active peers.
    /// It is also starting a new task to handle the incoming messages for this connection.
    fn add_peer(&mut self, new_connection: Connection) {
        if let Some(new_connection) = self
            .active_peers
            .add(&self.endpoint.peer_id(), new_connection)
        {
            let request_handler = InboundRequestHandler::new(
                self.config.clone(),
                new_connection,
                self.service.clone(),
                self.active_peers.clone(),
            );

            // TODO think about removing the need to pass in the active set of peers to the
            // connection handlers and instead process their removal from the main event loop
            self.connection_handlers.spawn(request_handler.start());
        }
    }

    fn handle_connect_request(
        &mut self,
        address: Address,
        peer_id: Option<PeerId>,
        oneshot: oneshot::Sender<Result<PeerId>>,
    ) {
        self.dial_peer(address, peer_id, oneshot);
    }

    fn handle_incoming(&mut self, incoming: Incoming) {
        trace!("received new incoming connection");

        let remote_address = incoming.remote_address();

        // Validate source address, if enabled.
        let incoming = if self.config.require_inbound_address_validation() {
            match incoming.validate_source() {
                Some(incoming) => incoming,
                None => return,
            }
        } else {
            incoming
        };

        // Apply per-source-IP inbound rate limit. Loopback sources are
        // exempt: they can only originate on this host (a remote attacker cannot
        // present a loopback source address), and exempting them avoids throttling
        // local/test topologies where many peers share a loopback address.
        if let Some(limiter) = self.inbound_rate_limiter.as_mut() {
            let ip = remote_address.ip();
            if !ip.is_loopback() && !limiter.check(ip, Instant::now()) {
                debug!(%remote_address, "dropping inbound connection: per-source-IP rate limit exceeded");
                incoming.ignore();
                return;
            }
        }

        // Admit the connection and begin the handshake.
        match incoming.accept() {
            Ok(connecting) => {
                self.pending_connections.spawn(Self::handle_incoming_task(
                    connecting,
                    self.config.clone(),
                    self.active_peers.clone(),
                    self.known_peers.clone(),
                ));
            }
            Err(e) => {
                debug!(%remote_address, "failed to accept inbound connection: {e}");
            }
        }
    }

    async fn handle_incoming_task(
        connecting: Connecting,
        config: Arc<Config>,
        active_peers: ActivePeers,
        known_peers: KnownPeers,
    ) -> ConnectingOutput {
        let fut = async {
            let connection = connecting.await?;

            // A probe connection only needs to verify reachability and our identity at the TLS
            // layer, which has now completed. Decline to admit it as a peer.
            if connection.server_name().as_deref() == Some(crate::crypto::PROBE_SERVER_NAME) {
                trace!(
                    peer_id = %connection.peer_id(),
                    "closing completed probe connection"
                );
                connection.close();
                return Err(anyhow::anyhow!("completed probe connection"));
            }

            // TODO close the connection explicitly with a reason once we have machine
            // readable errors. See https://github.com/MystenLabs/anemo/issues/13 for more info.
            match known_peers.get(&connection.peer_id()) {
                Some(PeerInfo {
                    affinity: PeerAffinity::High | PeerAffinity::Allowed,
                    ..
                }) => {
                    // Do nothing, let the connection through
                }
                Some(PeerInfo {
                    affinity: PeerAffinity::Never,
                    ..
                }) => {
                    return Err(anyhow::anyhow!(
                        "rejecting connection from peer {} due to having PeerAffinity::Never",
                        connection.peer_id()
                    ));
                }
                // Check connection Limits
                _ => {
                    if let Some(limit) = config.max_concurrent_connections() {
                        // We've hit the limit
                        // TODO maybe have a way to temporarily hold on to a "slot" so that we can ensure
                        // we don't go over this limit if multiple connections come in simultaneously.
                        if active_peers.len() >= limit {
                            // Connection doesn't meet the requirements to bypass the limit so bail
                            return Err(anyhow::anyhow!(
                                "dropping connection from peer {} due to connection limits",
                                connection.peer_id()
                            ));
                        }
                    }
                }
            }

            super::wire::handshake(connection).await
        };

        let connecting_result = tokio::time::timeout(config.connect_timeout(), fut)
            .await
            .map_err(Into::into)
            .and_then(std::convert::identity);

        ConnectingOutput {
            connecting_result,
            maybe_oneshot: None,
            target_address: None,
            target_peer_id: None,
        }
    }

    fn handle_connecting_result(
        &mut self,
        ConnectingOutput {
            connecting_result,
            maybe_oneshot,
            target_address,
            target_peer_id,
        }: ConnectingOutput,
    ) {
        // The peer decides how long the wire handshake takes, so look its cert up again here, in
        // case its records changed meanwhile, before it can stand in for a connection we have.
        let connecting_result = connecting_result.and_then(|connection| {
            let stands_for = self.known_peers.peer_id_for(connection.cert_key());
            if stands_for.as_ref().ok() == Some(&connection.peer_id()) {
                return Ok(connection);
            }
            connection.close();
            Err(anyhow::anyhow!(
                "cert of peer {} no longer stands for it",
                connection.peer_id()
            ))
        });

        match connecting_result {
            Ok(new_connection) => {
                let peer_id = new_connection.peer_id();
                debug!(peer_id =% peer_id, "new connection");
                self.add_peer(new_connection);
                if let Some(oneshot) = maybe_oneshot {
                    let _ = oneshot.send(Ok(peer_id));
                }
            }
            Err(e) => {
                debug!(
                    target_address = ?target_address,
                    target_peer_id = ?target_peer_id,
                    "connecting failed: {e}"
                );
                if let Some(oneshot) = maybe_oneshot {
                    let _ = oneshot.send(Err(e));
                }
                // Redials now a peer whose dial started before the keys changed, rather than at
                // the next check.
                let auth_changes = self.known_peers.auth_changes();
                if target_peer_id
                    .and_then(|peer_id| self.pending_dials.get(&peer_id))
                    .is_some_and(|(_, dial_auth_changes)| *dial_auth_changes != auth_changes)
                {
                    self.handle_connectivity_check(std::time::Instant::now(), false);
                }
            }
        }
    }

    /// Records changed after a connection was set up apply to that connection too. This runs
    /// right after each change, on this task, so it also catches a connection admitted after the
    /// check in `handle_connecting_result` but before the change.
    fn drop_connections_with_stale_certs(&mut self) {
        for peer_id in self.active_peers.peers() {
            let Some(connection) = self.active_peers.get(&peer_id) else {
                continue;
            };
            let stands_for = self.known_peers.peer_id_for(connection.cert_key());
            if stands_for.as_ref().ok() != Some(&peer_id) {
                info!(%peer_id, "dropping connection: its cert no longer stands for it");
                self.active_peers
                    .remove(&peer_id, DisconnectReason::Requested);
            }
        }
    }

    // TODO maybe look into marking an address as invalid if we weren't able to connect due to a
    // mismatching cryptographic identity
    /// `auth_changed` ends the dial backoff, since a peer that turned us away under the old keys
    /// may take us under the new ones.
    fn handle_connectivity_check(&mut self, now: std::time::Instant, auth_changed: bool) {
        let auth_changes = self.known_peers.auth_changes();
        // Drain any completed dials by checking if the oneshot channel has been filled or not
        self.pending_dials
            .retain(
                |peer_id, (oneshot, dial_auth_changes)| match oneshot.try_recv() {
                    // We were able to successfully dial the Peer
                    Ok(Ok(returned_peer_id)) => {
                        debug_assert_eq!(peer_id, &returned_peer_id);

                        self.dial_backoff_states.remove(peer_id);
                        false
                    }

                    // Dialing failed for some reason
                    Ok(Err(_)) => {
                        match self.dial_backoff_states.entry(*peer_id) {
                            Entry::Occupied(mut entry) => {
                                entry.get_mut().update(
                                    now,
                                    self.config.connection_backoff(),
                                    self.config.max_connection_backoff(),
                                );
                            }
                            Entry::Vacant(entry) => {
                                entry.insert(DialBackoffState::new(
                                    now,
                                    self.config.connection_backoff(),
                                    self.config.max_connection_backoff(),
                                ));
                            }
                        }
                        // The dial started before the keys changed, so it says nothing about how the
                        // peer takes us under the new ones.
                        if *dial_auth_changes != auth_changes {
                            self.dial_backoff_states.get_mut(peer_id).unwrap().backoff = now;
                        }

                        false
                    }

                    Err(oneshot::error::TryRecvError::Closed) => {
                        panic!("BUG: connection-manager never finished dialing a peer")
                    }

                    // Dialing is in progress
                    Err(oneshot::error::TryRecvError::Empty) => true,
                },
            );

        // Keeps the attempts, which pick the address to dial next.
        if auth_changed {
            for state in self.dial_backoff_states.values_mut() {
                state.backoff = now;
            }
        }

        self.drop_connections_with_stale_certs();

        let eligible: Vec<_> = {
            let active_peers = self.active_peers.inner();
            let known_peers = self.known_peers.inner();

            known_peers
                .values()
                .filter(|peer_info| {
                    matches!(peer_info.affinity, PeerAffinity::High)
                    && peer_info.peer_id != self.endpoint.peer_id() // We don't dial ourself
                    && !peer_info.address.is_empty() // The peer has an address we can dial
                    && !active_peers.contains(&peer_info.peer_id) // The node is not already connected.
                    && !self.pending_dials.contains_key(&peer_info.peer_id) // There is no pending dial to this node.
                    && self.dial_backoff_states  // check that `now` is after the backoff time, if it exists
                        .get(&peer_info.peer_id)
                        .map(|state| now >= state.backoff)
                        .unwrap_or(true)
                })
                .cloned()
                .collect()
        };

        // Limit the number of outstanding connections attempting to be established
        let number_to_dial = std::cmp::min(
            eligible.len(),
            self.config
                .max_concurrent_outstanding_connecting_connections()
                .saturating_sub(self.pending_connections.len()),
        );

        for mut peer in eligible.into_iter().take(number_to_dial) {
            let (sender, receiver) = oneshot::channel();

            // Select the index of the address to dial by mapping the number of attempts we've made
            // so far into the Peer's known addresses
            let idx = self
                .dial_backoff_states
                .get(&peer.peer_id)
                .map(|state| state.attempts)
                .unwrap_or(0)
                % peer.address.len();

            let address = peer.address.remove(idx);
            self.dial_peer(address, Some(peer.peer_id), sender);
            self.pending_dials
                .insert(peer.peer_id, (receiver, auth_changes));
        }

        // Clean up rate limiter buckets.
        if let Some(limiter) = self.inbound_rate_limiter.as_mut() {
            limiter.evict_idle(now);
        }
    }

    #[instrument(level = "trace", skip_all, fields(peer_id = ?peer_id, address = ?address))]
    fn dial_peer(
        &mut self,
        address: Address,
        peer_id: Option<PeerId>,
        oneshot: oneshot::Sender<Result<PeerId>>,
    ) {
        self.pending_connections.spawn(Self::dial_peer_task(
            self.endpoint.clone(),
            address,
            peer_id,
            oneshot,
            self.config.clone(),
        ));
    }

    // TODO maybe look at trying all addresses that are resolved vs just the first one.
    async fn dial_peer_task(
        endpoint: Arc<Endpoint>,
        target_address: Address,
        peer_id: Option<PeerId>,
        oneshot: oneshot::Sender<Result<PeerId>>,
        config: Arc<Config>,
    ) -> ConnectingOutput {
        let fut = async {
            let socket_addr = target_address.resolve().await?;
            let known_peers = endpoint.config().known_peers();
            let shown_auth_key_changes = known_peers.shown_auth_key_changes();
            let mut result = Self::dial(&endpoint, socket_addr, peer_id, false).await;
            // The peer asked for the cert of our separate key and has no record of it, like when
            // its records trail ours. If our key changed during the dial, the peer may take the
            // new one. The cert of our PeerId key it takes as long as it has no key on record
            // for us.
            if Self::refused_our_separate_key(&result)
                && known_peers.shown_auth_key_changes() != shown_auth_key_changes
            {
                result = Self::dial(&endpoint, socket_addr, peer_id, false).await;
            }
            if Self::refused_our_separate_key(&result) {
                result = Self::dial(&endpoint, socket_addr, peer_id, true).await;
            }
            result
        };

        let connecting_result = tokio::time::timeout(config.connect_timeout(), fut)
            .await
            .map_err(Into::into)
            .and_then(std::convert::identity);

        ConnectingOutput {
            connecting_result,
            maybe_oneshot: Some(oneshot),
            target_address: Some(target_address),
            target_peer_id: peer_id,
        }
    }

    async fn dial(
        endpoint: &Endpoint,
        socket_addr: std::net::SocketAddr,
        peer_id: Option<PeerId>,
        peer_id_cert_only: bool,
    ) -> Result<Connection> {
        let connection = match peer_id {
            Some(peer_id) => {
                endpoint
                    .connect_with_expected_peer_id(socket_addr, peer_id, peer_id_cert_only)?
                    .await?
            }
            None => {
                endpoint
                    .connect_unpinned(socket_addr, peer_id_cert_only)
                    .await?
            }
        };

        // The TLS verifier held the cert to `peer_id`, but the records may have changed
        // before the connection looked it up again.
        if let Some(peer_id) = peer_id {
            if connection.peer_id() != peer_id {
                return Err(anyhow::anyhow!(
                    "expected peer {peer_id}, connected to {}",
                    connection.peer_id()
                ));
            }
        }

        super::wire::handshake(connection).await
    }

    /// The peer closes right after the handshake, so we see it in the wire handshake.
    fn refused_our_separate_key(result: &Result<Connection>) -> bool {
        matches!(
            result.as_ref().err().and_then(|e| e.downcast_ref::<quinn::ConnectionError>()),
            Some(quinn::ConnectionError::ApplicationClosed(close))
                if close.error_code == crate::connection::NO_RECORD_FOR_KEY
        )
    }
}

/// The state needed to decide when and with which address another attempt to dial a peer should be
/// conducted.
#[derive(Debug)]
struct DialBackoffState {
    /// The earliest time in which we should attempt to dial this peer again.
    backoff: std::time::Instant,
    /// The number of attempts made to dial this peer.
    attempts: usize,
}

impl DialBackoffState {
    fn new(
        now: std::time::Instant,
        backoff_step: std::time::Duration,
        max_backoff: std::time::Duration,
    ) -> Self {
        let mut state = Self {
            backoff: now,
            attempts: 0,
        };

        state.update(now, backoff_step, max_backoff);
        state
    }

    fn update(
        &mut self,
        now: std::time::Instant,
        backoff_step: std::time::Duration,
        max_backoff: std::time::Duration,
    ) {
        self.attempts += 1;

        let backoff_duration = std::cmp::min(
            max_backoff,
            backoff_step.saturating_mul(self.attempts.try_into().unwrap_or(u32::MAX)),
        );

        self.backoff = now + backoff_duration;
    }
}

/// Handle that keeps all the peers for which we have an established
/// connection.
#[derive(Debug, Clone)]
pub(crate) struct ActivePeers(Arc<RwLock<ActivePeersInner>>);

impl ActivePeers {
    pub fn new(channel_size: usize) -> Self {
        Self(Arc::new(RwLock::new(ActivePeersInner::new(channel_size))))
    }

    #[allow(unused)]
    pub fn subscribe(&self) -> (broadcast::Receiver<PeerEvent>, Vec<PeerId>) {
        self.inner().subscribe()
    }

    pub fn peers(&self) -> Vec<PeerId> {
        self.inner().peers()
    }

    pub fn get(&self, peer_id: &PeerId) -> Option<Connection> {
        self.inner().get(peer_id)
    }

    pub fn remove(&self, peer_id: &PeerId, reason: DisconnectReason) {
        self.inner_mut().remove(peer_id, reason)
    }

    pub fn remove_with_stable_id(
        &self,
        peer_id: PeerId,
        stable_id: usize,
        reason: DisconnectReason,
    ) {
        self.inner_mut()
            .remove_with_stable_id(peer_id, stable_id, reason)
    }

    #[must_use]
    fn add(&self, own_peer_id: &PeerId, new_connection: Connection) -> Option<Connection> {
        self.inner_mut().add(own_peer_id, new_connection)
    }

    fn inner(&self) -> std::sync::RwLockReadGuard<'_, ActivePeersInner> {
        self.0.read().unwrap()
    }

    fn inner_mut(&self) -> std::sync::RwLockWriteGuard<'_, ActivePeersInner> {
        self.0.write().unwrap()
    }

    fn len(&self) -> usize {
        self.inner().len()
    }

    pub fn downgrade(&self) -> ActivePeersRef {
        ActivePeersRef(Arc::downgrade(&self.0))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ActivePeersRef(std::sync::Weak<RwLock<ActivePeersInner>>);

impl ActivePeersRef {
    pub fn upgrade(&self) -> Option<ActivePeers> {
        self.0.upgrade().map(ActivePeers)
    }
}

#[derive(Debug)]
struct ActivePeersInner {
    connections: HashMap<PeerId, Connection>,
    peer_event_sender: broadcast::Sender<PeerEvent>,
}

impl ActivePeersInner {
    fn new(channel_size: usize) -> Self {
        let (sender, _receiver) = broadcast::channel(channel_size);
        Self {
            connections: Default::default(),
            peer_event_sender: sender,
        }
    }

    fn subscribe(&self) -> (broadcast::Receiver<PeerEvent>, Vec<PeerId>) {
        let peers = self.peers();
        let receiver = self.peer_event_sender.subscribe();
        (receiver, peers)
    }

    fn peers(&self) -> Vec<PeerId> {
        self.connections.keys().copied().collect()
    }

    fn len(&self) -> usize {
        self.connections.len()
    }

    fn get(&self, peer_id: &PeerId) -> Option<Connection> {
        self.connections.get(peer_id).cloned()
    }

    fn contains(&self, peer_id: &PeerId) -> bool {
        self.connections.contains_key(peer_id)
    }

    fn remove(&mut self, peer_id: &PeerId, reason: DisconnectReason) {
        if let Some(connection) = self.connections.remove(peer_id) {
            // maybe actually provide reason to other side?
            connection.close();

            self.send_event(PeerEvent::LostPeer(*peer_id, reason));
        }
    }

    fn remove_with_stable_id(
        &mut self,
        peer_id: PeerId,
        stable_id: usize,
        reason: DisconnectReason,
    ) {
        match self.connections.entry(peer_id) {
            Entry::Occupied(entry) => {
                // Only remove the entry if the stable id matches
                if entry.get().stable_id() == stable_id {
                    let (peer_id, connection) = entry.remove_entry();
                    // maybe actually provide reason to other side?
                    connection.close();

                    self.send_event(PeerEvent::LostPeer(peer_id, reason));
                }
            }
            Entry::Vacant(_) => {}
        }
    }

    fn send_event(&self, event: PeerEvent) {
        // We don't care if anyone is listening
        let _ = self.peer_event_sender.send(event);
    }

    #[must_use]
    fn add(&mut self, own_peer_id: &PeerId, new_connection: Connection) -> Option<Connection> {
        // TODO drop Connection if you've somehow connected out ourself

        let peer_id = new_connection.peer_id();
        match self.connections.entry(peer_id) {
            Entry::Occupied(mut entry) => {
                if Self::simultaneous_dial_tie_breaking(
                    own_peer_id,
                    &peer_id,
                    entry.get().origin(),
                    new_connection.origin(),
                ) {
                    debug!("closing old connection with {peer_id:?} to mitigate simultaneous dial");
                    let old_connection = entry.insert(new_connection.clone());
                    old_connection.close();
                    self.send_event(PeerEvent::LostPeer(peer_id, DisconnectReason::Requested));
                } else {
                    debug!("closing new connection with {peer_id:?} to mitigate simultaneous dial");
                    new_connection.close();
                    // Early return to avoid standing up Incoming Request handlers
                    return None;
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(new_connection.clone());
            }
        }

        self.send_event(PeerEvent::NewPeer(peer_id));

        Some(new_connection)
    }

    /// In the event two peers simultaneously dial each other we need to be able to do
    /// tie-breaking to determine which connection to keep and which to drop in a deterministic
    /// way. One simple way is to compare our local PeerId with that of the remote's PeerId and
    /// keep the connection where the peer with the greater PeerId is the dialer.
    ///
    /// Returns `true` if the existing connection should be dropped and `false` if the new
    /// connection should be dropped.
    fn simultaneous_dial_tie_breaking(
        own_peer_id: &PeerId,
        remote_peer_id: &PeerId,
        existing_origin: ConnectionOrigin,
        new_origin: ConnectionOrigin,
    ) -> bool {
        match (existing_origin, new_origin) {
            // If the remote dials while an existing connection is open, the older connection is
            // dropped.
            (ConnectionOrigin::Inbound, ConnectionOrigin::Inbound) => true,
            // We should never dial the same peer twice, but if we do drop the old connection
            (ConnectionOrigin::Outbound, ConnectionOrigin::Outbound) => true,
            (ConnectionOrigin::Inbound, ConnectionOrigin::Outbound) => remote_peer_id < own_peer_id,
            (ConnectionOrigin::Outbound, ConnectionOrigin::Inbound) => own_peer_id < remote_peer_id,
        }
    }
}

/// Why [`KnownPeers::set_auth_keys`] left out a key of a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SkippedAuthKey {
    /// The key does not have the length of its scheme.
    WrongLength,
    /// The peer is listed with more than [`MAX_AUTH_KEYS_PER_PEER`] distinct usable keys. It
    /// keeps the first [`MAX_AUTH_KEYS_PER_PEER`] of them, in the order they were listed.
    SeveralKeys,
    /// The key is also listed for this other peer, so a certificate of it could stand for either.
    SharedWith(PeerId),
}

/// How many keys a peer can have on record at once: enough for the key it rotates from and the
/// one it rotates to.
pub const MAX_AUTH_KEYS_PER_PEER: usize = 2;

/// A handle that keeps all the peers which we have registered and are known to us.
#[derive(Clone, Debug, Default)]
pub struct KnownPeers {
    peers: Arc<RwLock<HashMap<PeerId, PeerInfo>>>,
    // Apart from `peers`, so a `PeerInfo` rebuilt on an address change can't drop the key its
    // peer has to authenticate with.
    auth_keys: Arc<RwLock<HashMap<PeerId, Vec<AuthPublicKey>>>>,
    // Whether `auth_keys` ever held a key. Never goes back to false.
    had_auth_keys: Arc<AtomicBool>,
    // `Authentication::PeerIdKey` rolls back to before separate keys, so they are kept but not
    // used.
    ignore_auth_keys: bool,
    // The node these records are for.
    node: Option<PeerId>,
    // The separate key the node shows, if any. It changes with `Network::set_auth_private_key`.
    shown_auth_key: Arc<RwLock<Option<AuthPublicKey>>>,
    // Counts changes of `shown_auth_key`, so a dial can tell that the key changed while it ran.
    shown_auth_key_changes: Arc<AtomicU64>,
    // Counts changes of `auth_keys` or `shown_auth_key`, so the connection manager can tell that
    // a dial started before one.
    auth_changes: Arc<AtomicU64>,
    // Held while the records or the shown key change, so the own-key check sees both as they
    // end up.
    auth_update: Arc<Mutex<()>>,
    // Wakes the connection manager when the records or the shown key change, to drop
    // connections whose cert the records no longer take and to redial peers right away.
    // `notify_one` keeps a permit, so a change made while the manager is busy is not missed.
    pub(crate) auth_keys_changed: Arc<tokio::sync::Notify>,
}

impl KnownPeers {
    pub fn new() -> Self {
        Default::default()
    }

    pub(crate) fn for_authentication(authentication: Authentication) -> Self {
        Self {
            ignore_auth_keys: authentication == Authentication::PeerIdKey,
            ..Default::default()
        }
    }

    pub(crate) fn for_node(
        authentication: Authentication,
        peer_id: PeerId,
        auth_key: Option<AuthPublicKey>,
    ) -> Self {
        Self {
            node: Some(peer_id),
            shown_auth_key: Arc::new(RwLock::new(auth_key)),
            ..Self::for_authentication(authentication)
        }
    }

    /// Runs `show`, which makes the node show `auth_key`, records that it does, and warns if the
    /// records turn it away. Does nothing if the node shows `auth_key` already.
    pub(crate) fn set_shown_auth_key(&self, auth_key: Option<AuthPublicKey>, show: impl FnOnce()) {
        let _update = self.auth_update.lock().unwrap();
        if *self.shown_auth_key.read().unwrap() == auth_key {
            return;
        }
        show();
        *self.shown_auth_key.write().unwrap() = auth_key;
        self.shown_auth_key_changes.fetch_add(1, Ordering::AcqRel);
        self.warn_on_own_key_problem();
        self.auth_changed();
    }

    pub(crate) fn shown_auth_key_changes(&self) -> u64 {
        self.shown_auth_key_changes.load(Ordering::Acquire)
    }

    pub(crate) fn auth_changes(&self) -> u64 {
        self.auth_changes.load(Ordering::Acquire)
    }

    fn auth_changed(&self) {
        self.auth_changes.fetch_add(1, Ordering::AcqRel);
        self.auth_keys_changed.notify_one();
    }

    fn warn_on_own_key_problem(&self) {
        let auth_keys = self.auth_keys.read().unwrap();
        if let (Some(own), Some(problem)) = (&self.node, self.own_key_problem(&auth_keys)) {
            warn!(peer_id = %own, "{problem}");
        }
    }

    /// Sets the keys peers authenticate with next to their `PeerId` key (see
    /// [`AuthPrivateKey::public_key`](crate::AuthPrivateKey::public_key)), replacing all keys set
    /// before. Inserting or removing a peer's [`PeerInfo`] leaves its key as it is.
    ///
    /// A peer with a key here has to show it: the certificate of its `PeerId` key alone is
    /// refused. A certificate of a separate key names no peer, so it stands for the peer that has
    /// that key here. Each key has to be one its peer proved it holds, for example with a proof of
    /// possession when it was registered, or a peer could claim another's key and be credited
    /// with its connections.
    ///
    /// A peer can have up to [`MAX_AUTH_KEYS_PER_PEER`] keys, so that it can rotate its key: the
    /// certificate of any of them stands for it. List the same peer once per key; an entry listed
    /// twice counts once.
    ///
    /// A key that can't be used is left out with a warning, and the peer keeps its other keys: a
    /// key of the wrong length, or a key listed for two peers, which then holds for neither. A
    /// peer listed with more than [`MAX_AUTH_KEYS_PER_PEER`] usable keys keeps the first ones
    /// listed. A peer left with no key connects with its `PeerId` key alone, like one with no key
    /// here, even if it had a key before.
    ///
    /// Older nodes drop a peer listed with two keys and take it by its `PeerId` key alone, so list
    /// two keys only once every node that uses these records runs this version.
    ///
    /// Returns every peer that lost a key, with the reason for the first key left out. Any of them
    /// is worth an alert. A peer that keeps another key is turned away once it shows the one left
    /// out. A peer with none left, for which [`auth_keys`](Self::auth_keys) is empty, does not
    /// have to show a separate key anymore.
    ///
    /// If none of the keys set for this node is the one it shows, or it shows none, this logs a
    /// warning: peers that use the same record turn the node away. It also warns if the key this
    /// node shows is set for another peer, since those peers take the node for that one.
    /// `PeerIdKey` peers ignore both.
    ///
    /// New connections follow the keys right away. A connection already open is dropped as soon
    /// as the network sees the change, if its certificate no longer stands for its peer.
    #[must_use = "a peer that lost a key may be turned away, or connect with its `PeerId` key alone"]
    pub fn set_auth_keys(
        &self,
        auth_keys: impl IntoIterator<Item = (PeerId, AuthPublicKey)>,
    ) -> HashMap<PeerId, SkippedAuthKey> {
        // In the order listed, so the keys kept and the peer named for a shared key don't depend
        // on hashing.
        let mut listed: Vec<(PeerId, Vec<AuthPublicKey>)> = Vec::new();
        for (peer_id, key) in auth_keys {
            let keys = match listed.iter_mut().find(|(p, _)| *p == peer_id) {
                Some((_, keys)) => keys,
                None => {
                    listed.push((peer_id, Vec::new()));
                    &mut listed.last_mut().unwrap().1
                }
            };
            if !keys.contains(&key) {
                keys.push(key);
            }
        }

        let mut holders: HashMap<&AuthPublicKey, Vec<PeerId>> = HashMap::new();
        for (peer_id, keys) in &listed {
            for key in keys {
                holders.entry(key).or_default().push(*peer_id);
            }
        }

        let mut new = HashMap::new();
        let mut skipped = HashMap::new();
        for (peer_id, keys) in &listed {
            let mut usable = Vec::new();
            for key in keys {
                let reason = if !key.has_valid_length() {
                    SkippedAuthKey::WrongLength
                } else if let Some(other) = holders[key].iter().find(|other| *other != peer_id) {
                    SkippedAuthKey::SharedWith(*other)
                } else {
                    usable.push(key.clone());
                    continue;
                };
                warn!(%peer_id, ?reason, "skipping a key of this peer");
                skipped.entry(*peer_id).or_insert(reason);
            }
            if usable.len() > MAX_AUTH_KEYS_PER_PEER {
                let reason = SkippedAuthKey::SeveralKeys;
                warn!(%peer_id, ?reason, "keeping only the first keys of this peer");
                skipped.entry(*peer_id).or_insert(reason);
                usable.truncate(MAX_AUTH_KEYS_PER_PEER);
            }
            if !usable.is_empty() {
                new.insert(*peer_id, usable);
            }
        }

        let _update = self.auth_update.lock().unwrap();
        // Before the keys, so we never list a scheme we don't take yet.
        if !new.is_empty() {
            self.had_auth_keys.store(true, Ordering::Release);
        }
        let changed = *self.auth_keys.read().unwrap() != new;
        *self.auth_keys.write().unwrap() = new;
        // Both ends only log the refusals at debug.
        self.warn_on_own_key_problem();
        if changed {
            self.auth_changed();
        }
        skipped
    }

    /// What peers that use `auth_keys` would get wrong about this node, if anything.
    fn own_key_problem(&self, auth_keys: &HashMap<PeerId, Vec<AuthPublicKey>>) -> Option<String> {
        let own = self.node.as_ref()?;
        let shown = self.shown_auth_key.read().unwrap();
        let holder = auth_keys
            .iter()
            .find(|(_, keys)| shown.as_ref().is_some_and(|shown| keys.contains(shown)))
            .map(|(peer_id, _)| peer_id);
        match holder {
            Some(holder) if holder == own => None,
            Some(holder) => Some(format!(
                "the key this node shows is on record for peer {holder}, so peers that use that \
                 record take this node for it"
            )),
            None => auth_keys.contains_key(own).then(|| {
                "this node does not show a key on record for it, so peers that use that record \
                 turn it away"
                    .to_owned()
            }),
        }
    }

    /// The keys set for `peer_id` with [`set_auth_keys`](Self::set_auth_keys), in the order
    /// they were listed. Empty if it has none.
    pub fn auth_keys(&self, peer_id: &PeerId) -> Vec<AuthPublicKey> {
        self.auth_keys
            .read()
            .unwrap()
            .get(peer_id)
            .cloned()
            .unwrap_or_default()
    }

    /// The keys peers have to authenticate with, none with `Authentication::PeerIdKey`.
    fn recorded_keys(
        &self,
    ) -> Option<std::sync::RwLockReadGuard<'_, HashMap<PeerId, Vec<AuthPublicKey>>>> {
        (!self.ignore_auth_keys).then(|| self.auth_keys.read().unwrap())
    }

    pub(crate) fn has_recorded_key(&self, peer_id: &PeerId) -> bool {
        self.recorded_keys()
            .is_some_and(|keys| keys.contains_key(peer_id))
    }

    pub(crate) fn has_auth_key_besides(&self, own_peer_id: &PeerId) -> bool {
        self.recorded_keys()
            .is_some_and(|keys| keys.keys().any(|peer_id| peer_id != own_peer_id))
    }

    pub(crate) fn had_auth_keys(&self) -> bool {
        self.had_auth_keys.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn add_auth_key(&self, peer_id: PeerId, key: AuthPublicKey) {
        let mut auth_keys = self.auth_keys.read().unwrap().clone();
        auth_keys.insert(peer_id, vec![key]);
        let auth_keys = auth_keys
            .into_iter()
            .flat_map(|(peer_id, keys)| keys.into_iter().map(move |key| (peer_id, key)));
        let skipped = self.set_auth_keys(auth_keys);
        assert!(skipped.is_empty(), "{skipped:?}");
    }

    pub fn remove(&self, peer_id: &PeerId) -> Option<PeerInfo> {
        self.inner_mut().remove(peer_id)
    }

    pub fn remove_all(&self) -> impl Iterator<Item = PeerInfo> {
        std::mem::take(&mut *self.inner_mut()).into_values()
    }

    pub fn get(&self, peer_id: &PeerId) -> Option<PeerInfo> {
        self.inner().get(peer_id).cloned()
    }

    pub fn get_all(&self) -> Vec<PeerInfo> {
        self.inner().values().cloned().collect()
    }

    /// The peer a cert of `key` stands for. A PeerId key stands for its own peer, unless that
    /// peer has a key on record: its PeerId key alone would then still be enough to connect as
    /// it. A separate key stands for the peer that has it among its keys on record, and for no
    /// one if none does.
    pub(crate) fn peer_id_for(&self, key: &CertKey) -> Result<PeerId> {
        let recorded_keys = self.recorded_keys();
        let recorded_keys = recorded_keys.as_deref();
        match key {
            CertKey::PeerId(peer_id) => {
                if recorded_keys.is_some_and(|keys| keys.contains_key(peer_id)) {
                    return Err(anyhow::anyhow!(
                        "peer {peer_id} did not show a key recorded for it"
                    ));
                }
                Ok(*peer_id)
            }
            // `set_auth_keys` keeps each key to one peer.
            CertKey::Auth(key) => recorded_keys
                .into_iter()
                .flatten()
                .find(|(_, recorded)| recorded.contains(key))
                .map(|(peer_id, _)| *peer_id)
                .ok_or_else(|| anyhow::anyhow!("no peer has this key on record")),
        }
    }

    pub fn insert(&self, peer_info: PeerInfo) -> Option<PeerInfo> {
        self.inner_mut().insert(peer_info.peer_id, peer_info)
    }

    pub fn batch_update<'a>(
        &self,
        to_remove: impl Iterator<Item = &'a PeerId>,
        to_insert: impl Iterator<Item = PeerInfo>,
    ) -> (Vec<Option<PeerInfo>>, Vec<Option<PeerInfo>>) {
        let mut inner = self.inner_mut();
        let removed = to_remove.map(|peer_id| inner.remove(peer_id)).collect();
        let inserted = to_insert
            .map(|peer_info| inner.insert(peer_info.peer_id, peer_info))
            .collect();
        (removed, inserted)
    }

    fn inner(&self) -> std::sync::RwLockReadGuard<'_, HashMap<PeerId, PeerInfo>> {
        self.peers.read().unwrap()
    }

    fn inner_mut(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<PeerId, PeerInfo>> {
        self.peers.write().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn key(byte: u8) -> AuthPublicKey {
        AuthPublicKey::MlDsa44(Bytes::from(vec![byte; 1312]))
    }

    #[test]
    fn cert_stands_for_the_peer_that_has_its_key_on_record() {
        let known_peers = KnownPeers::new();
        let (peer_id, other) = (PeerId([1; 32]), PeerId([2; 32]));
        let stands_for = |cert_key| known_peers.peer_id_for(&cert_key).ok();

        // With nothing on record, a separate key could be anyone's.
        assert_eq!(stands_for(CertKey::PeerId(peer_id)), Some(peer_id));
        assert_eq!(stands_for(CertKey::Auth(key(3))), None);

        known_peers.add_auth_key(peer_id, key(3));
        assert_eq!(stands_for(CertKey::Auth(key(3))), Some(peer_id));
        // The peer showed the cert of its PeerId key.
        assert_eq!(stands_for(CertKey::PeerId(peer_id)), None);
        assert_eq!(stands_for(CertKey::PeerId(other)), Some(other));

        // Rebuilding the peer's record, like on an address change, keeps its key.
        known_peers.insert(PeerInfo {
            peer_id,
            affinity: PeerAffinity::Allowed,
            address: vec![],
        });
        known_peers.remove(&peer_id);
        assert_eq!(stands_for(CertKey::Auth(key(3))), Some(peer_id));

        // Keys are replaced as a whole.
        assert!(known_peers.set_auth_keys([(other, key(3))]).is_empty());
        assert_eq!(stands_for(CertKey::Auth(key(3))), Some(other));
        assert_eq!(stands_for(CertKey::PeerId(peer_id)), Some(peer_id));
    }

    #[test]
    fn cert_of_any_recorded_key_stands_for_the_peer() {
        let known_peers = KnownPeers::new();
        let (peer_id, other) = (PeerId([1; 32]), PeerId([2; 32]));
        let stands_for = |cert_key| known_peers.peer_id_for(&cert_key).ok();

        let skipped = known_peers.set_auth_keys([(peer_id, key(3)), (peer_id, key(4))]);
        assert!(skipped.is_empty());
        assert_eq!(known_peers.auth_keys(&peer_id), vec![key(3), key(4)]);
        assert_eq!(stands_for(CertKey::Auth(key(3))), Some(peer_id));
        assert_eq!(stands_for(CertKey::Auth(key(4))), Some(peer_id));
        assert_eq!(stands_for(CertKey::PeerId(peer_id)), None);

        assert!(known_peers.set_auth_keys([(peer_id, key(4))]).is_empty());
        assert_eq!(stands_for(CertKey::Auth(key(3))), None);
        assert_eq!(stands_for(CertKey::Auth(key(4))), Some(peer_id));

        assert!(known_peers
            .set_auth_keys([(peer_id, key(3)), (peer_id, key(4)), (other, key(5))])
            .is_empty());
        assert_eq!(stands_for(CertKey::Auth(key(5))), Some(other));
    }

    #[test]
    fn only_a_change_of_records_or_shown_key_counts() {
        let peer_id = PeerId([1; 32]);
        let known_peers = KnownPeers::for_node(Authentication::SeparateKey, peer_id, Some(key(1)));
        let records = [(peer_id, key(1)), (PeerId([2; 32]), key(2))];

        assert!(known_peers.set_auth_keys(records.clone()).is_empty());
        let changes = known_peers.auth_changes();
        assert!(known_peers.set_auth_keys(records).is_empty());
        known_peers.set_shown_auth_key(Some(key(1)), || {});
        assert_eq!(known_peers.auth_changes(), changes);

        known_peers.set_shown_auth_key(Some(key(3)), || {});
        assert_eq!(known_peers.auth_changes(), changes + 1);
        assert!(known_peers.set_auth_keys([(peer_id, key(3))]).is_empty());
        assert_eq!(known_peers.auth_changes(), changes + 2);
    }

    #[test]
    fn set_auth_keys_skips_keys_it_could_not_tell_apart_or_match() {
        use SkippedAuthKey::*;

        let known_peers = KnownPeers::new();
        let peer = |byte| PeerId([byte; 32]);
        // Like a key in a SubjectPublicKeyInfo.
        let wrapped = AuthPublicKey::MlDsa44(Bytes::from(vec![5; 1334]));
        for byte in 1..=5 {
            known_peers.add_auth_key(peer(byte), key(byte));
        }

        let skipped = known_peers.set_auth_keys([
            // The same entry twice is fine.
            (peer(1), key(1)),
            (peer(1), key(1)),
            (peer(2), key(2)),
            (peer(3), key(2)),
            (peer(4), key(3)),
            (peer(4), key(4)),
            (peer(4), key(9)),
            (peer(5), wrapped.clone()),
            // A key that can't be used goes and is reported, and the peer keeps the others.
            (peer(6), key(6)),
            (peer(6), key(2)),
            (peer(7), key(7)),
            (peer(7), wrapped.clone()),
        ]);
        // Key 2 is listed for peers 2, 3 and 6. Each names the first other peer listed with it.
        assert_eq!(
            skipped,
            HashMap::from([
                (peer(2), SharedWith(peer(3))),
                (peer(3), SharedWith(peer(2))),
                (peer(4), SeveralKeys),
                (peer(5), WrongLength),
                (peer(6), SharedWith(peer(2))),
                (peer(7), WrongLength),
            ])
        );
        assert_eq!(known_peers.auth_keys(&peer(1)), vec![key(1)]);
        // Too many keys still holds the peer to the first ones listed.
        assert_eq!(known_peers.auth_keys(&peer(4)), vec![key(3), key(4)]);
        let stands_for = known_peers.peer_id_for(&CertKey::PeerId(peer(4)));
        assert!(stands_for.is_err());
        assert_eq!(known_peers.auth_keys(&peer(6)), vec![key(6)]);
        assert_eq!(known_peers.auth_keys(&peer(7)), vec![key(7)]);
        // A peer left with no key loses the key it had, and is back to its PeerId key.
        for byte in [2, 3, 5] {
            assert!(known_peers.auth_keys(&peer(byte)).is_empty());
            let stands_for = known_peers.peer_id_for(&CertKey::PeerId(peer(byte)));
            assert_eq!(stands_for.ok(), Some(peer(byte)));
        }

        // With no usable key at all, the result is the only way for the caller to tell.
        let skipped = known_peers.set_auth_keys([(peer(1), wrapped)]);
        assert_eq!(skipped, HashMap::from([(peer(1), WrongLength)]));
        assert!(known_peers.auth_keys(&peer(1)).is_empty());
    }

    #[test]
    fn own_key_problem_compares_the_records_with_the_key_shown() {
        let (own, other) = (PeerId([1; 32]), PeerId([2; 32]));
        let problem = |shown, auth_keys: &[(PeerId, AuthPublicKey)]| {
            let mut records: HashMap<PeerId, Vec<AuthPublicKey>> = HashMap::new();
            for (peer_id, key) in auth_keys {
                records.entry(*peer_id).or_default().push(key.clone());
            }
            KnownPeers::for_node(Authentication::default(), own, shown).own_key_problem(&records)
        };

        assert_eq!(problem(Some(key(1)), &[]), None);
        assert_eq!(
            problem(Some(key(1)), &[(own, key(1)), (other, key(2))]),
            None
        );
        assert_eq!(problem(None, &[(other, key(2))]), None);
        // Either of the node's keys on record will do, like while it rotates.
        for shown in [key(1), key(4)] {
            assert_eq!(problem(Some(shown), &[(own, key(1)), (own, key(4))]), None);
        }

        for shown in [None, Some(key(3))] {
            let problem = problem(shown, &[(own, key(1))]).unwrap();
            assert!(problem.contains("does not show a key on record"));
        }
        for auth_keys in [vec![(other, key(1))], vec![(other, key(1)), (own, key(3))]] {
            let problem = problem(Some(key(1)), &auth_keys).unwrap();
            assert!(problem.contains(&other.to_string()));
        }
    }

    /// `PeerIdKey` is the rollback, so it goes back to taking every peer by its PeerId key.
    #[test]
    fn peer_id_key_authentication_ignores_auth_keys() {
        let known_peers = KnownPeers::for_authentication(Authentication::PeerIdKey);
        let (peer_id, other) = (PeerId([1; 32]), PeerId([2; 32]));
        known_peers.add_auth_key(peer_id, key(3));

        assert_eq!(known_peers.auth_keys(&peer_id), vec![key(3)]);
        assert!(!known_peers.has_recorded_key(&peer_id));
        assert!(!known_peers.has_auth_key_besides(&other));
        assert_eq!(
            known_peers.peer_id_for(&CertKey::PeerId(peer_id)).ok(),
            Some(peer_id)
        );
        assert!(known_peers.peer_id_for(&CertKey::Auth(key(3))).is_err());
    }

    #[test]
    fn backoff() {
        // GIVEN
        let now = Instant::now();

        let back_off_step = Duration::from_secs(5);
        let max_back_off = Duration::from_secs(60);

        // WHEN
        let mut state = DialBackoffState::new(now, back_off_step, max_back_off);

        // THEN
        assert_eq!(state.attempts, 1);
        assert_eq!(state.backoff - now, back_off_step.saturating_mul(1));

        // WHEN
        for attempt in 2..=12 {
            state.update(now, back_off_step, max_back_off);

            // THEN
            assert_eq!(state.attempts, attempt);
            assert_eq!(
                state.backoff - now,
                back_off_step.saturating_mul(attempt as u32)
            );
        }

        for attempt in 13..=15 {
            // WHEN
            state.update(now, back_off_step, max_back_off);

            // THEN we should expect to get from now on only the max backoff
            assert_eq!(state.attempts, attempt);
            assert_eq!(state.backoff - now, max_back_off);
        }
    }

    #[tokio::test]
    async fn shutdown() {
        let socket = std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = socket.local_addr().unwrap();
        let config = crate::config::EndpointConfig::random("test");
        let endpoint = Arc::new(Endpoint::new(config, socket).unwrap());
        let (connection_manager, sender) = ConnectionManager::new(
            Default::default(),
            endpoint,
            ActivePeers::new(1),
            Default::default(),
            echo_service(),
        );

        connection_manager.shutdown().await;
        assert!(sender.is_closed());
        // Should be able to rebind the socket immediately
        std::net::UdpSocket::bind(address).unwrap();
    }

    fn echo_service() -> BoxCloneService<Request<Bytes>, Response<Bytes>, Infallible> {
        let handle = move |request: Request<Bytes>| async move {
            trace!("received: {}", request.body().escape_ascii());
            let response = Response::new(request.into_body());
            Result::<Response<Bytes>, Infallible>::Ok(response)
        };

        tower::ServiceExt::boxed_clone(tower::service_fn(handle))
    }
}
