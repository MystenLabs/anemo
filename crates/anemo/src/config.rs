use crate::{
    crypto::{CertVerifier, ExpectedCertVerifier, PeerIdKeyCertVerifier, PROBE_SERVER_NAME},
    AuthPrivateKey, KnownPeers, PeerId, Result,
};
use mysten_mldsa_native_rs::{mldsa44, RND_LENGTH};
use pkcs8::EncodePrivateKey;
use quinn::VarInt;
use rand::{rngs::OsRng, RngCore};
use rcgen::{CertificateParams, KeyPair};
use rustls::client::danger::ServerCertVerifier;
use rustls::client::ResolvesClientCert;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use rustls::server::{ClientHello, ResolvesServerCert, ResolvesServerCertUsingSni};
use rustls::sign::CertifiedKey;
use rustls::SignatureScheme;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    num::NonZeroU32,
    sync::{Arc, RwLock},
    time::Duration,
};

/// Configuration for a [`Network`](crate::Network).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub struct Config {
    /// Configuration for the underlying QUIC transport.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quic: Option<QuicConfig>,

    /// Key-exchange groups to offer, see [`KeyExchange`].
    ///
    /// If unspecified, this will default to [`KeyExchange::Hybrid`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_exchange: Option<KeyExchange>,

    /// Certificates to authenticate with, see [`Authentication`].
    ///
    /// If unspecified, this will default to [`Authentication::SeparateKey`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authentication: Option<Authentication>,

    /// Size of the internal `ConnectionManager`s mailbox.
    ///
    /// One example of how this mailbox is used is for submitting
    /// connection requests via [`Network::connect`](crate::Network::connect).
    ///
    /// If unspecified, this will default to `128`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_manager_channel_capacity: Option<usize>,

    /// Trigger connectivity checks every interval.
    ///
    /// If unspecified, this will default to `5,000` milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connectivity_check_interval_ms: Option<u64>,

    /// Maximum delay between 2 consecutive attempts to connect with a peer.
    ///
    /// If unspecified, this will default to `60,000` milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_connection_backoff_ms: Option<u64>,

    /// The backoff step size, in milliseconds, used to calculate the delay between two consecutive
    /// attempts to connect with a peer.
    ///
    /// If unspecified, this will default to `10,000` milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_backoff_ms: Option<u64>,

    /// Set a timeout, in milliseconds, for all inbound and outbound connects.
    ///
    /// In unspecified, this will default to `10,000` milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_timeout_ms: Option<u64>,

    /// Maximum number of concurrent connections to attempt to establish at a given point in time.
    ///
    /// If unspecified, this will default to `100`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_outstanding_connecting_connections: Option<usize>,

    /// Maximum number of concurrent connections to have established at a given point in time.
    ///
    /// This limit is applied in the following ways:
    ///  - Inbound connections from [`KnownPeers`] with [`PeerAffinity::High`] or
    ///    [`PeerAffinity::Allowed`] bypass this limit. All other inbound
    ///    connections are only accepted if the total number of inbound and outbound
    ///    connections, irrespective of affinity, is less than this limit.
    ///  - Outbound connections explicitly made by the application via [`Network::connect`] or
    ///    [`Network::connect_with_peer_id`] bypass this limit.
    ///  - Outbound connections made in the background, due to configured [`KnownPeers`], to peers with
    ///    [`PeerAffinity::High`] bypass this limit and are always attempted.
    ///
    /// If unspecified, there will be no limit on the number of concurrent connections.
    ///
    /// [`KnownPeers`]: crate::KnownPeers
    /// [`PeerAffinity::Allowed`]: crate::types::PeerAffinity::Allowed
    /// [`PeerAffinity::High`]: crate::types::PeerAffinity::High
    /// [`Network::connect`]: crate::Network::connect
    /// [`Network::connect_with_peer_id`]: crate::Network::connect_with_peer_id
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_connections: Option<usize>,

    /// Whether to require QUIC source-address validation (via a stateless Retry
    /// packet) before beginning the TLS handshake for an inbound connection whose
    /// source address has not yet been validated.
    ///
    /// When enabled, the first attempt from an unvalidated address is answered with
    /// a Retry instead of starting the handshake, forcing the peer to prove it can
    /// receive traffic at its claimed address.
    ///
    /// If unspecified, this defaults to `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_inbound_address_validation: Option<bool>,

    /// Maximum sustained rate, per source IP, of new inbound connections admitted to
    /// the TLS handshake, as a token-bucket refill rate in connections per second.
    /// Inbound attempts from a source IP exceeding this rate are dropped before the
    /// handshake begins.
    ///
    /// If unspecified, this defaults to `10`. Setting it to `0` disables per-IP
    /// inbound connection rate limiting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound_connection_rate_limit_per_ip: Option<u32>,

    /// Token-bucket burst size for `inbound_connection_rate_limit_per_ip`, i.e. the
    /// maximum number of inbound connections from a single source IP that may be
    /// admitted in an instantaneous burst.
    ///
    /// If unspecified, this defaults to `100`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound_connection_rate_limit_burst_per_ip: Option<u32>,

    /// Size of the broadcast channel use for subscribing to
    /// [`PeerEvent`](crate::types::PeerEvent)s via
    /// [`Network::subscribe`](crate::Network::subscribe).
    ///
    /// If unspecified, this will default to `128`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_event_broadcast_channel_capacity: Option<usize>,

    /// Set the maximum frame size in bytes.
    ///
    /// This controls the maximum size of a request or response. Acts as the default
    /// for both directions when [`Config::max_request_frame_size`] or
    /// [`Config::max_response_frame_size`] are not set.
    ///
    /// If unspecified, there will be no limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_frame_size: Option<usize>,

    /// Set the maximum frame size in bytes for request messages.
    ///
    /// If unspecified, falls back to [`Config::max_frame_size`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_request_frame_size: Option<usize>,

    /// Set the maximum frame size in bytes for response messages.
    ///
    /// If unspecified, falls back to [`Config::max_frame_size`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_response_frame_size: Option<usize>,

    /// Set a timeout, in milliseconds, for all inbound requests.
    ///
    /// When an inbound timeout is hit when processing a request a Response is sent to the
    /// requestor with a [`StatusCode::RequestTimeout`] status code.
    ///
    /// In unspecified, no default timeout will be configured.
    ///
    /// [`StatusCode::RequestTimeout`]: crate::types::response::StatusCode
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound_request_timeout_ms: Option<u64>,

    /// Set a timeout, in milliseconds, for all outbound requests.
    ///
    /// When an outbound timeout is hit a timeout error will be returned.
    ///
    /// In unspecified, no default timeout will be configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outbound_request_timeout_ms: Option<u64>,

    /// Set a timeout, in milliseconds, until the peers are notified when network
    /// is shutting down
    ///
    /// If unspecified, then this will default to 1 minute (60 * 1_000 ms)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shutdown_idle_timeout_ms: Option<u64>,
}

/// Configuration for the underlying QUIC transport.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub struct QuicConfig {
    /// Maximum number of incoming bidirectional streams that may be open concurrently.
    ///
    /// Must be nonzero for the peer to open any bidirectional streams.
    ///
    /// If unspecified, this will default to `100`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_bidi_streams: Option<u64>,

    /// Maximum number of incoming unidirectional streams that may be open concurrently.
    ///
    /// Must be nonzero for the peer to open any unidirectional streams.
    ///
    /// If unspecified, this will default to `100`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_uni_streams: Option<u64>,

    /// Maximum number of bytes a peer may transmit without acknowledgement on any one stream
    /// before becoming blocked.
    ///
    /// If unspecified, this will default to 1.25MB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_receive_window: Option<u64>,

    /// Maximum number of bytes a peer may transmit across all streams of a connection before
    /// becoming blocked.
    ///
    /// If unspecified, this will default to unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receive_window: Option<u64>,

    /// Maximum number of bytes to transmit to a peer without acknowledgment
    ///
    /// If unspecified, this will default to 10MB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_window: Option<u64>,

    /// Maximum quantity of out-of-order crypto layer data to buffer
    ///
    /// If unspecified, this will default to 16KiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crypto_buffer_size: Option<usize>,

    /// How long to wait to hear from a peer before timing out a connection.
    ///
    /// In the absence of any keep-alive messages, connections will be closed if they remain idle
    /// for at least this duration.
    ///
    /// If unspecified, this will default to `10,000` milliseconds.
    ///
    /// Maximum possible value is 2^62 milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_idle_timeout_ms: Option<u64>,

    /// Interval at which to send keep-alives to maintain otherwise idle connections.
    ///
    /// Keep-alives prevent otherwise idle connections from timing out.
    ///
    /// If unspecified, this will default to `None`, disabling keep-alives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_alive_interval_ms: Option<u64>,

    /// Size of the send buffer on the UDP socket (`SO_SNDBUF`).
    ///
    /// If unspecified, this will use the operating system default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_send_buffer_size: Option<usize>,

    /// Size of the receive buffer on the UDP socket (`SO_RCVBUF`).
    ///
    /// If unspecified, this will use the operating system default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_receive_buffer_size: Option<usize>,

    /// If true, failure to set UDP socket buffer sizes as requested above will not
    /// prevent a Network from starting.
    #[serde(default)]
    pub allow_failed_socket_buffer_size_setting: bool,
}

impl Config {
    pub(crate) fn transport_config(&self) -> quinn::TransportConfig {
        self.quic
            .as_ref()
            .map(QuicConfig::transport_config)
            .unwrap_or_default()
    }

    pub(crate) fn connection_manager_channel_capacity(&self) -> usize {
        const CONNECTION_MANAGER_CHANNEL_CAPACITY: usize = 128;

        self.connection_manager_channel_capacity
            .unwrap_or(CONNECTION_MANAGER_CHANNEL_CAPACITY)
    }

    pub(crate) fn connectivity_check_interval(&self) -> Duration {
        const CONNECTIVITY_CHECK_INTERVAL_MS: u64 = 5_000; // 5 seconds

        Duration::from_millis(
            self.connectivity_check_interval_ms
                .unwrap_or(CONNECTIVITY_CHECK_INTERVAL_MS),
        )
    }

    pub(crate) fn max_connection_backoff(&self) -> Duration {
        const MAX_CONNECTION_BACKOFF_MS: u64 = 60_000; // 1 minute

        Duration::from_millis(
            self.max_connection_backoff_ms
                .unwrap_or(MAX_CONNECTION_BACKOFF_MS),
        )
    }

    pub(crate) fn connection_backoff(&self) -> Duration {
        const CONNECTION_BACKOFF_MS: u64 = 10_000; // 10 seconds

        Duration::from_millis(self.connection_backoff_ms.unwrap_or(CONNECTION_BACKOFF_MS))
    }

    pub(crate) fn connect_timeout(&self) -> Duration {
        const CONNECTION_TIMEOUT_MS: u64 = 10_000; // 10 seconds

        Duration::from_millis(self.connect_timeout_ms.unwrap_or(CONNECTION_TIMEOUT_MS))
    }

    pub(crate) fn max_concurrent_outstanding_connecting_connections(&self) -> usize {
        const MAX_CONCURRENT_OUTSTANDING_CONNECTING_CONNECTIONS: usize = 100;

        self.max_concurrent_outstanding_connecting_connections
            .unwrap_or(MAX_CONCURRENT_OUTSTANDING_CONNECTING_CONNECTIONS)
    }

    pub(crate) fn max_concurrent_connections(&self) -> Option<usize> {
        self.max_concurrent_connections
    }

    pub(crate) fn require_inbound_address_validation(&self) -> bool {
        const DEFAULT: bool = true;

        self.require_inbound_address_validation.unwrap_or(DEFAULT)
    }

    /// Sustained per-source-IP inbound connection admission rate in connections per
    /// second. Returns `None` only when explicitly disabled by configuring `0`.
    pub(crate) fn inbound_connection_rate_limit_per_ip(&self) -> Option<NonZeroU32> {
        const DEFAULT_RATE_PER_SEC: u32 = 10;

        // `NonZeroU32::new` yields `None` for a configured `0`, i.e. rate limiting off.
        NonZeroU32::new(
            self.inbound_connection_rate_limit_per_ip
                .unwrap_or(DEFAULT_RATE_PER_SEC),
        )
    }

    pub(crate) fn inbound_connection_rate_limit_burst_per_ip(&self) -> NonZeroU32 {
        const DEFAULT_BURST: u32 = 100;

        // A configured burst of `0` is nonsensical (it would admit nothing); fall back
        // to the default in that case as well as when unset.
        self.inbound_connection_rate_limit_burst_per_ip
            .and_then(NonZeroU32::new)
            .unwrap_or_else(|| NonZeroU32::new(DEFAULT_BURST).expect("DEFAULT_BURST is nonzero"))
    }

    pub(crate) fn peer_event_broadcast_channel_capacity(&self) -> usize {
        const PEER_EVENT_BROADCAST_CHANNEL_CAPACITY: usize = 128;

        self.peer_event_broadcast_channel_capacity
            .unwrap_or(PEER_EVENT_BROADCAST_CHANNEL_CAPACITY)
    }

    pub(crate) fn request_frame_size(&self) -> Option<usize> {
        self.max_request_frame_size.or(self.max_frame_size)
    }

    pub(crate) fn response_frame_size(&self) -> Option<usize> {
        self.max_response_frame_size.or(self.max_frame_size)
    }

    pub(crate) fn inbound_request_timeout(&self) -> Option<Duration> {
        self.inbound_request_timeout_ms.map(Duration::from_millis)
    }

    pub(crate) fn outbound_request_timeout(&self) -> Option<Duration> {
        self.outbound_request_timeout_ms.map(Duration::from_millis)
    }

    pub(crate) fn shutdown_idle_timeout(&self) -> Duration {
        const DEFAULT_SHUTDOWN_IDLE_TIMEOUT_MS: u64 = 60_000; // 1 minute

        self.shutdown_idle_timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(Duration::from_millis(DEFAULT_SHUTDOWN_IDLE_TIMEOUT_MS))
    }
}

impl QuicConfig {
    pub(crate) fn transport_config(&self) -> quinn::TransportConfig {
        let mut config = quinn::TransportConfig::default();

        if let Some(max) = self
            .max_concurrent_bidi_streams
            .map(|n| VarInt::try_from(n).unwrap_or(VarInt::MAX))
        {
            config.max_concurrent_bidi_streams(max);
        }

        if let Some(max) = self
            .max_concurrent_uni_streams
            .map(|n| VarInt::try_from(n).unwrap_or(VarInt::MAX))
        {
            config.max_concurrent_uni_streams(max);
        }

        if let Some(max) = self
            .stream_receive_window
            .map(|n| VarInt::try_from(n).unwrap_or(VarInt::MAX))
        {
            config.stream_receive_window(max);
        }

        if let Some(max) = self
            .receive_window
            .map(|n| VarInt::try_from(n).unwrap_or(VarInt::MAX))
        {
            config.receive_window(max);
        }

        if let Some(n) = self.send_window {
            config.send_window(n);
        }

        if let Some(n) = self.crypto_buffer_size {
            config.crypto_buffer_size(n);
        }

        if let Some(max) = self
            .max_idle_timeout_ms
            .map(|n| VarInt::try_from(n).unwrap_or(VarInt::MAX))
            .map(Into::into)
        {
            config.max_idle_timeout(Some(max));
        }

        if let Some(keep_alive_interval) = self.keep_alive_interval_ms.map(Duration::from_millis) {
            config.keep_alive_interval(Some(keep_alive_interval));
        }

        config
    }
}

/// Key-exchange groups offered in the TLS handshake.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum KeyExchange {
    /// X25519MLKEM768, and X25519 for peers without it.
    #[default]
    Hybrid,
    /// What anemo offered before: X25519, secp256r1, secp384r1. This is to roll back. From rustls
    /// 0.23.49, two such nodes settle on secp384r1 and take a retry for it.
    Classical,
}

/// Certificates a node authenticates with in the TLS handshake.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Authentication {
    /// Take the certificate of a separate key from peers that have it on record, and show ours to
    /// peers that list its scheme. Everyone else gets the certificate of the `PeerId` key.
    #[default]
    SeparateKey,
    /// What anemo did before: the certificate of the `PeerId` key only, even with an
    /// `auth_private_key`, nothing else from peers, and keys set with
    /// [`KnownPeers::set_auth_keys`] are not used. This is to roll back. A peer that has this
    /// node's key on record still turns it away, so for a whole network clearing the keys is the
    /// rollback.
    PeerIdKey,
}

/// rustls' default groups change between versions: from 0.23.48, secp384r1 comes before X25519. So
/// set ours.
fn crypto_provider(key_exchange: KeyExchange) -> Arc<rustls::crypto::CryptoProvider> {
    use rustls::crypto::aws_lc_rs::{default_provider, kx_group};

    let groups = match key_exchange {
        // Only X25519 next to it: from 0.23.49 a rustls server picks secp384r1 over the X25519 key
        // share a classical peer sends, at the cost of a retry. Anemo up to 845a9b5 offers rustls'
        // defaults, so built with 0.23.48 or later it sends a secp384r1 share and takes a retry
        // here.
        KeyExchange::Hybrid => vec![kx_group::X25519MLKEM768, kx_group::X25519],
        KeyExchange::Classical => vec![kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1],
    };

    let mut provider = default_provider();
    provider.kx_groups = groups;
    Arc::new(provider)
}

/// The certs of our separate key, one for each of our server names, if we have an
/// `auth_private_key` and not [`Authentication::PeerIdKey`]. Every cert resolver shares one, so
/// the key can change while the network runs.
#[derive(Clone, Debug, Default)]
pub(crate) struct AuthCerts(Arc<RwLock<Option<ShownAuthCerts>>>);

/// When we show the cert of our separate key, and the cert for each server name.
type ShownAuthCerts = (ShowAuthCert, HashMap<String, Arc<CertifiedKey>>);

impl AuthCerts {
    fn new(auth_private_key: Option<&AuthPrivateKey>, server_names: &[String]) -> Self {
        let auth_certs = Self::default();
        auth_certs.set(auth_private_key, server_names);
        auth_certs
    }

    /// Handshakes that start after this show the cert of `auth_private_key`, or none.
    fn set(&self, auth_private_key: Option<&AuthPrivateKey>, server_names: &[String]) {
        let certs = auth_private_key.map(|auth_private_key| {
            let show = ShowAuthCert {
                scheme: auth_private_key.scheme(),
            };
            let certs = server_names
                .iter()
                .map(|server_name| {
                    let cert =
                        EndpointConfigBuilder::generate_auth_cert(auth_private_key, server_name);
                    // rustls lowercases the SNI it hands the resolver.
                    (server_name.to_ascii_lowercase(), Arc::new(cert))
                })
                .collect();
            (show, certs)
        });
        *self.0.write().unwrap() = certs;
    }

    /// The cert of our separate key for `server_name`, if we show it to a peer that lists
    /// `sigschemes`.
    fn resolve(
        &self,
        server_name: &str,
        sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        let certs = self.0.read().unwrap();
        let (show, certs) = certs.as_ref()?;
        if !show.to(sigschemes) {
            return None;
        }
        certs.get(&server_name.to_ascii_lowercase()).cloned()
    }
}

/// Our certs for one server name: the one of our PeerId key, and the one of a separate key if we
/// have one.
#[derive(Clone, Debug)]
pub(crate) struct CertifiedKeys {
    server_name: String,
    peer_id: Arc<CertifiedKey>,
    auth: Option<AuthCerts>,
}

impl CertifiedKeys {
    fn peer_id_only(&self) -> Self {
        Self {
            server_name: self.server_name.clone(),
            peer_id: self.peer_id.clone(),
            auth: None,
        }
    }
}

/// When we show the cert of our separate key in place of the one of our PeerId key.
#[derive(Clone, Debug)]
pub(crate) struct ShowAuthCert {
    /// What a peer has to list. A peer that does not list it would fail on the cert.
    scheme: SignatureScheme,
}

impl ShowAuthCert {
    /// To a peer that lists the scheme, whatever our own records say, so they can't keep us from
    /// a peer whose records got to our key first. A peer that dials us by PeerId lists it only
    /// if it has our key on record. Any other may list it without, and then refuses the cert:
    /// a dial from it falls back to a dial listing only the PeerId scheme, and a dial from us
    /// to one showing only the cert of our PeerId key.
    fn to(&self, sigschemes: &[SignatureScheme]) -> bool {
        sigschemes.contains(&self.scheme)
    }
}

impl ResolvesClientCert for CertifiedKeys {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        let auth = self.auth.as_ref();
        Some(
            auth.and_then(|auth| auth.resolve(&self.server_name, sigschemes))
                .unwrap_or_else(|| self.peer_id.clone()),
        )
    }

    fn has_certs(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct ServerCertResolver {
    peer_id: ResolvesServerCertUsingSni,
    auth: AuthCerts,
}

impl ResolvesServerCert for ServerCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let auth = client_hello.server_name().and_then(|server_name| {
            self.auth
                .resolve(server_name, client_hello.signature_schemes())
        });
        auth.or_else(|| self.peer_id.resolve(client_hello))
    }
}

/// Lets rcgen and rustls sign with mldsa-native: rcgen the cert, rustls the handshake.
#[derive(Clone, Debug)]
struct PqKeyPair(Arc<(mldsa44::SigningKey, mldsa44::VerifyingKey)>);

impl PqKeyPair {
    fn ml_dsa_44(seed: &[u8; 32]) -> Self {
        Self(Arc::new(crate::crypto::ml_dsa_44_keypair(seed)))
    }

    /// Hedged with fresh randomness, the default of FIPS 204.
    fn sign_hedged(&self, message: &[u8]) -> Vec<u8> {
        let mut rnd = [0; RND_LENGTH];
        OsRng.fill_bytes(&mut rnd);
        let signature = self.0 .0.sign(message, b"", &rnd);
        signature
            .expect("only fails on a context over 255 bytes")
            .as_ref()
            .to_vec()
    }
}

impl rcgen::PublicKeyData for PqKeyPair {
    fn der_bytes(&self) -> &[u8] {
        self.0 .1.as_ref()
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ML_DSA_44
    }
}

impl rcgen::SigningKey for PqKeyPair {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        Ok(self.sign_hedged(message))
    }
}

impl rustls::sign::SigningKey for PqKeyPair {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn rustls::sign::Signer>> {
        if offered.contains(&SignatureScheme::ML_DSA_44) {
            Some(Box::new(self.clone()))
        } else {
            None
        }
    }

    // Only matters for TLS 1.2, which has no value for ML-DSA. rustls gives its own ML-DSA keys
    // this one too.
    fn algorithm(&self) -> rustls::SignatureAlgorithm {
        rustls::SignatureAlgorithm::Unknown(0)
    }
}

impl rustls::sign::Signer for PqKeyPair {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        Ok(self.sign_hedged(message))
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ML_DSA_44
    }
}

#[derive(Debug, Default)]
pub(crate) struct EndpointConfigBuilder {
    /// Ed25519 Private Key
    pub private_key: Option<[u8; 32]>,

    /// Note that the end-entity certificate must have the
    /// [Subject Alternative Name](https://tools.ietf.org/html/rfc6125#section-4.1)
    /// extension to describe, e.g., the valid DNS name.
    pub server_name: Option<String>,

    /// Server accepts both `server_name` and `alternate_server_name`
    /// connections from clients. However client only uses `server_name` when
    /// initiating outbound connections.
    pub alternate_server_name: Option<String>,

    pub transport_config: Option<quinn::TransportConfig>,

    pub key_exchange: Option<KeyExchange>,

    pub authentication: Option<Authentication>,

    /// Private Key to authenticate with, if not the Ed25519 one
    pub auth_private_key: Option<AuthPrivateKey>,
}

impl EndpointConfigBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn key_exchange(mut self, key_exchange: KeyExchange) -> Self {
        self.key_exchange = Some(key_exchange);
        self
    }

    pub fn authentication(mut self, authentication: Authentication) -> Self {
        self.authentication = Some(authentication);
        self
    }

    pub fn server_name<T: Into<String>>(mut self, server_name: T) -> Self {
        self.server_name = Some(server_name.into());
        self
    }

    pub fn alternate_server_name<T: Into<String>>(mut self, server_name: Option<T>) -> Self {
        self.alternate_server_name = server_name.map(Into::into);
        self
    }

    pub fn transport_config(mut self, transport_config: quinn::TransportConfig) -> Self {
        self.transport_config = Some(transport_config);
        self
    }

    pub fn private_key(mut self, private_key: [u8; 32]) -> Self {
        self.private_key = Some(private_key);
        self
    }

    pub fn auth_private_key(mut self, auth_private_key: Option<AuthPrivateKey>) -> Self {
        self.auth_private_key = auth_private_key;
        self
    }

    #[cfg(test)]
    pub(crate) fn random_private_key(self) -> Self {
        let mut rng = rand::thread_rng();
        let mut bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rng, &mut bytes[..]);

        self.private_key(bytes)
    }

    pub fn build(self) -> Result<EndpointConfig> {
        let keypair = ed25519::KeypairBytes {
            secret_key: self.private_key.unwrap(),
            public_key: None,
        };

        // Derive our quic reset key from our private key using an HKDF
        let reset_key = crate::crypto::construct_reset_key(&keypair.secret_key);
        let quinn_endpoint_config = quinn::EndpointConfig::new(Arc::new(reset_key));

        let primary_server_name = self.server_name.unwrap();
        let transport_config = Arc::new(self.transport_config.unwrap_or_default());
        let crypto_provider = crypto_provider(self.key_exchange.unwrap_or_default());
        let authentication = self.authentication.unwrap_or_default();
        let (peer_id_cert, _) = Self::generate_cert(&keypair, &primary_server_name);
        let peer_id = crate::crypto::peer_id_from_certificate(&peer_id_cert).unwrap();
        let auth_private_key = self
            .auth_private_key
            .filter(|_| authentication == Authentication::SeparateKey);
        let known_peers = KnownPeers::for_node(
            authentication,
            peer_id,
            auth_private_key.as_ref().map(AuthPrivateKey::public_key),
        );
        let alternate_server_name = self.alternate_server_name;
        let server_names: Vec<String> = [
            Some(primary_server_name.clone()),
            alternate_server_name.clone(),
        ]
        .into_iter()
        .flatten()
        .chain([PROBE_SERVER_NAME.to_owned()])
        .collect();
        let auth_certs = AuthCerts::new(auth_private_key.as_ref(), &server_names);

        let cert_verifier = Arc::new(CertVerifier {
            server_names: vec![primary_server_name.clone()],
            authentication,
            known_peers: known_peers.clone(),
            peer_id,
        });
        let certified_keys = |server_name: &str| {
            Self::certified_keys(&keypair, auth_certs.clone(), server_name, &crypto_provider)
        };
        let primary_certs = Arc::new(certified_keys(&primary_server_name)?);

        // Client only uses the primary `server_name` when initiating outbound connections
        // so only needs the primary certificates.
        let client_config = Self::client_config(
            primary_certs.clone(),
            cert_verifier.clone(),
            transport_config.clone(),
            crypto_provider.clone(),
        )?;

        // Always register a dedicated probe certificate/server-name in the cert resolver so any node
        // can be probed (the client selects it via SNI). It is intentionally not added to the
        // client-cert verifier: probing clients still authenticate with their primary certificate.
        let probe_cert_entry = (
            PROBE_SERVER_NAME.to_owned(),
            certified_keys(PROBE_SERVER_NAME)?,
        );
        let primary_cert_entry = (
            primary_server_name.clone(),
            CertifiedKeys::clone(&primary_certs),
        );

        let server_config = match alternate_server_name {
            Some(alternate_server_name) => {
                let alternate_certs = certified_keys(&alternate_server_name)?;
                let cert_verifier = Arc::new(CertVerifier {
                    server_names: vec![primary_server_name.clone(), alternate_server_name.clone()],
                    authentication,
                    known_peers: known_peers.clone(),
                    peer_id,
                });
                Self::server_config(
                    vec![
                        primary_cert_entry,
                        (alternate_server_name, alternate_certs),
                        probe_cert_entry,
                    ],
                    cert_verifier,
                    transport_config.clone(),
                    crypto_provider.clone(),
                )
            }
            _ => Self::server_config(
                vec![primary_cert_entry, probe_cert_entry],
                cert_verifier,
                transport_config.clone(),
                crypto_provider.clone(),
            ),
        }?;

        Ok(EndpointConfig {
            peer_id,
            client_certs: primary_certs,
            auth_certs,
            server_names,
            authentication,
            known_peers,
            crypto_provider,
            quinn_server_config: server_config,
            quinn_client_config: client_config,
            server_name: primary_server_name,
            transport_config,
            quinn_endpoint_config,
        })
    }

    fn generate_cert(
        keypair: &ed25519::KeypairBytes,
        server_name: &str,
    ) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        let pkcs8 = keypair.to_pkcs8_der().unwrap();
        let key_der = PrivateKeyDer::Pkcs8(pkcs8.as_bytes().to_vec().into());
        let keypair = KeyPair::from_der_and_sign_algo(&key_der, &rcgen::PKCS_ED25519).unwrap();
        let certificate = CertificateParams::new(vec![server_name.to_owned()])
            .unwrap()
            .self_signed(&keypair)
            .unwrap();

        let certificate_der = certificate.der().to_owned();

        (certificate_der, key_der)
    }

    /// Cert for our separate key. It names no PeerId: a peer takes it for whichever peer has
    /// this key on record.
    fn generate_auth_cert(auth_private_key: &AuthPrivateKey, server_name: &str) -> CertifiedKey {
        match auth_private_key {
            AuthPrivateKey::MlDsa44(seed) => {
                let key = PqKeyPair::ml_dsa_44(seed);
                let certificate = CertificateParams::new(vec![server_name.to_owned()])
                    .unwrap()
                    .self_signed(&key)
                    .unwrap();
                CertifiedKey::new(vec![certificate.der().to_owned()], Arc::new(key))
            }
        }
    }

    fn certified_keys(
        keypair: &ed25519::KeypairBytes,
        auth: AuthCerts,
        server_name: &str,
        crypto_provider: &rustls::crypto::CryptoProvider,
    ) -> Result<CertifiedKeys> {
        let (peer_id_cert, key_der) = Self::generate_cert(keypair, server_name);
        let key = crypto_provider
            .key_provider
            .load_private_key(key_der)
            .map_err(|_| anyhow::anyhow!("invalid private key"))?;

        Ok(CertifiedKeys {
            server_name: server_name.to_owned(),
            peer_id: Arc::new(CertifiedKey::new(vec![peer_id_cert], key)),
            auth: Some(auth),
        })
    }

    fn server_crypto(
        certs: Vec<(String, CertifiedKeys)>,
        cert_verifier: Arc<CertVerifier>,
        crypto_provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> Result<rustls::ServerConfig> {
        // All server names share one `AuthCerts`.
        let auth = certs
            .iter()
            .find_map(|(_, certs)| certs.auth.clone())
            .unwrap_or_default();
        let mut server_cert_resolver = ServerCertResolver {
            peer_id: ResolvesServerCertUsingSni::new(),
            auth,
        };
        for (server_name, certs) in certs {
            server_cert_resolver
                .peer_id
                .add(&server_name, CertifiedKey::clone(&certs.peer_id))?;
        }

        let mut config = rustls::ServerConfig::builder_with_provider(crypto_provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(cert_verifier)
            .with_cert_resolver(Arc::new(server_cert_resolver));
        // A resumed handshake skips the cert verifier and reuses the peer's cert from the first
        // one, which the records may no longer take. So no handshake resumes.
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        config.send_tls13_tickets = 0;
        Ok(config)
    }

    fn server_config(
        certs: Vec<(String, CertifiedKeys)>,
        cert_verifier: Arc<CertVerifier>,
        transport_config: Arc<quinn::TransportConfig>,
        crypto_provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> Result<quinn::ServerConfig> {
        let server_crypto = Self::server_crypto(certs, cert_verifier, crypto_provider)?;

        let mut server = quinn::ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(server_crypto).unwrap(),
        ));
        server.transport = transport_config;
        Ok(server)
    }

    fn client_crypto(
        certs: Arc<CertifiedKeys>,
        cert_verifier: Arc<dyn ServerCertVerifier>,
        crypto_provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> Result<rustls::ClientConfig> {
        let mut config = rustls::ClientConfig::builder_with_provider(crypto_provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(cert_verifier)
            .with_client_cert_resolver(certs);
        // See `server_crypto`.
        config.resumption = rustls::client::Resumption::disabled();
        Ok(config)
    }

    fn client_config(
        certs: Arc<CertifiedKeys>,
        cert_verifier: Arc<CertVerifier>,
        transport_config: Arc<quinn::TransportConfig>,
        crypto_provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> Result<quinn::ClientConfig> {
        let client_crypto = Self::client_crypto(certs, cert_verifier, crypto_provider)?;

        let mut client = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(client_crypto).unwrap(),
        ));
        client.transport_config(transport_config);
        Ok(client)
    }
}

#[derive(Debug)]
pub(crate) struct EndpointConfig {
    peer_id: PeerId,
    // Store client certificates for outbound connections initiation
    client_certs: Arc<CertifiedKeys>,
    auth_certs: AuthCerts,
    // Every server name we have certs for, to make the certs of a new separate key.
    server_names: Vec<String>,
    authentication: Authentication,
    known_peers: KnownPeers,
    crypto_provider: Arc<rustls::crypto::CryptoProvider>,
    quinn_server_config: quinn::ServerConfig,
    quinn_client_config: quinn::ClientConfig,

    /// Note that the end-entity certificate must have the
    /// [Subject Alternative Name](https://tools.ietf.org/html/rfc6125#section-4.1)
    /// extension to describe, e.g., the valid DNS name.
    server_name: String,

    transport_config: Arc<quinn::TransportConfig>,
    quinn_endpoint_config: quinn::EndpointConfig,
}

impl EndpointConfig {
    pub fn builder() -> EndpointConfigBuilder {
        EndpointConfigBuilder::new()
    }

    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Replaces the separate key we show, for handshakes that start after this. Connections
    /// already open keep the cert they were set up with. A `PeerIdKey` node shows none.
    pub fn set_auth_private_key(&self, auth_private_key: Option<AuthPrivateKey>) {
        let auth_private_key =
            auth_private_key.filter(|_| self.authentication == Authentication::SeparateKey);
        let auth_key = auth_private_key.as_ref().map(AuthPrivateKey::public_key);
        self.known_peers.set_shown_auth_key(auth_key, || {
            self.auth_certs
                .set(auth_private_key.as_ref(), &self.server_names)
        });
    }

    /// Shared with the network, since the records decide which certs are listed, shown and
    /// taken.
    pub fn known_peers(&self) -> &KnownPeers {
        &self.known_peers
    }

    fn cert_verifier(&self, server_name: &str) -> CertVerifier {
        CertVerifier {
            server_names: vec![server_name.into()],
            authentication: self.authentication,
            known_peers: self.known_peers.clone(),
            peer_id: self.peer_id,
        }
    }

    pub fn quinn_endpoint_config(&self) -> quinn::EndpointConfig {
        self.quinn_endpoint_config.clone()
    }

    pub fn server_config(&self) -> &quinn::ServerConfig {
        &self.quinn_server_config
    }

    pub fn client_config(&self) -> &quinn::ClientConfig {
        &self.quinn_client_config
    }

    /// `peer_id_cert_only` keeps the cert of our separate key back, for a peer that refused it.
    fn client_config_with_verifier(
        &self,
        verifier: impl ServerCertVerifier + 'static,
        peer_id_cert_only: bool,
    ) -> quinn::ClientConfig {
        let certs = if peer_id_cert_only {
            Arc::new(self.client_certs.peer_id_only())
        } else {
            self.client_certs.clone()
        };
        let client_crypto = EndpointConfigBuilder::client_crypto(
            certs,
            Arc::new(verifier),
            self.crypto_provider.clone(),
        )
        .unwrap();

        let mut client = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(client_crypto).unwrap(),
        ));
        client.transport_config(self.transport_config.clone());
        client
    }

    pub fn client_config_with_expected_server_identity(
        &self,
        peer_id: PeerId,
        peer_id_cert_only: bool,
    ) -> quinn::ClientConfig {
        self.client_config_with_verifier(
            ExpectedCertVerifier(self.cert_verifier(self.server_name()), peer_id),
            peer_id_cert_only,
        )
    }

    /// Client config for a dial to an unknown peer.
    pub(crate) fn client_config_for_unknown_peer(
        &self,
        peer_id_cert_only: bool,
    ) -> quinn::ClientConfig {
        if !peer_id_cert_only {
            return self.client_config().clone();
        }
        self.client_config_with_verifier(self.cert_verifier(self.server_name()), true)
    }

    /// Client config for a dial to an unknown peer that lists only the scheme of the PeerId key,
    /// so the peer shows the cert of that key.
    pub(crate) fn client_config_for_peer_id_key(
        &self,
        peer_id_cert_only: bool,
    ) -> quinn::ClientConfig {
        self.client_config_with_verifier(
            PeerIdKeyCertVerifier(self.cert_verifier(self.server_name())),
            peer_id_cert_only,
        )
    }

    /// Client config for a probe connection: verifies the server's identity matches `peer_id` and
    /// uses the dedicated probe server-name so the server can recognize and decline the probe (see
    /// [`PROBE_SERVER_NAME`]). The probe must also pass `PROBE_SERVER_NAME` as the SNI when dialing.
    pub fn client_config_for_probe(&self, peer_id: PeerId) -> quinn::ClientConfig {
        self.client_config_with_verifier(
            ExpectedCertVerifier(self.cert_verifier(PROBE_SERVER_NAME), peer_id),
            false,
        )
    }

    #[cfg(test)]
    pub(crate) fn random(server_name: &str) -> Self {
        Self::builder()
            .random_private_key()
            .server_name(server_name)
            .build()
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{crypto::CertKey, types::AuthPublicKey};
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::ServerName;
    use rustls::{HandshakeKind, NamedGroup};
    use KeyExchange::{Classical, Hybrid};

    const SERVER_NAME: &str = "test";

    fn random_keypair() -> ed25519::KeypairBytes {
        let mut secret_key = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut secret_key);
        ed25519::KeypairBytes {
            secret_key,
            public_key: None,
        }
    }

    /// One side of a handshake: its keys, its records and what it lists.
    struct Node {
        keypair: ed25519::KeypairBytes,
        auth_private_key: Option<AuthPrivateKey>,
        authentication: Authentication,
        known_peers: KnownPeers,
    }

    impl Node {
        fn new() -> Self {
            Self::with_authentication(Authentication::SeparateKey)
        }

        fn with_authentication(authentication: Authentication) -> Self {
            Self {
                keypair: random_keypair(),
                auth_private_key: None,
                authentication,
                known_peers: KnownPeers::for_authentication(authentication),
            }
        }

        fn with_auth_key() -> Self {
            let seed = random_keypair().secret_key;
            Self {
                auth_private_key: Some(AuthPrivateKey::MlDsa44(seed)),
                ..Self::new()
            }
        }

        fn peer_id(&self) -> PeerId {
            let (cert, _) = EndpointConfigBuilder::generate_cert(&self.keypair, SERVER_NAME);
            crate::crypto::peer_id_from_certificate(&cert).unwrap()
        }

        /// Puts the keys of `nodes` on record here, which may include our own.
        fn record(&self, nodes: &[&Node]) {
            let keys = nodes.iter().filter_map(|node| {
                let key = node.auth_private_key.as_ref()?.public_key();
                Some((node.peer_id(), key))
            });
            let skipped = self.known_peers.set_auth_keys(keys);
            assert!(skipped.is_empty(), "{skipped:?}");
        }

        fn verifier(&self) -> CertVerifier {
            CertVerifier {
                server_names: vec![SERVER_NAME.to_owned()],
                authentication: self.authentication,
                known_peers: self.known_peers.clone(),
                peer_id: self.peer_id(),
            }
        }

        fn certified_keys(&self, provider: &CryptoProvider) -> CertifiedKeys {
            let auth = AuthCerts::new(self.auth_private_key.as_ref(), &[SERVER_NAME.to_owned()]);
            EndpointConfigBuilder::certified_keys(&self.keypair, auth, SERVER_NAME, provider)
                .unwrap()
        }

        fn client(&self, provider: Arc<CryptoProvider>) -> Arc<rustls::ClientConfig> {
            let certs = Arc::new(self.certified_keys(&provider));
            let verifier = Arc::new(self.verifier());
            Arc::new(EndpointConfigBuilder::client_crypto(certs, verifier, provider).unwrap())
        }

        fn server(&self, provider: Arc<CryptoProvider>) -> Arc<rustls::ServerConfig> {
            let certs = vec![(SERVER_NAME.to_owned(), self.certified_keys(&provider))];
            let verifier = Arc::new(self.verifier());
            Arc::new(EndpointConfigBuilder::server_crypto(certs, verifier, provider).unwrap())
        }

        /// What a peer reads from the cert of our PeerId key.
        fn peer_id_cert_key(&self) -> CertKey {
            CertKey::PeerId(self.peer_id())
        }

        /// What a peer reads from the cert of our separate key.
        fn auth_cert_key(&self) -> CertKey {
            CertKey::Auth(self.auth_private_key.as_ref().unwrap().public_key())
        }
    }

    fn client_tls(provider: Arc<CryptoProvider>) -> Arc<rustls::ClientConfig> {
        Node::new().client(provider)
    }

    fn server_tls(provider: Arc<CryptoProvider>) -> Arc<rustls::ServerConfig> {
        Node::new().server(provider)
    }

    /// quinn has no public API for the negotiated group, so drive rustls directly.
    fn handshake(
        client: &Arc<rustls::ClientConfig>,
        server: &Arc<rustls::ServerConfig>,
    ) -> (NamedGroup, HandshakeKind) {
        let (client, server) = connect(client, server);

        let group = client.negotiated_key_exchange_group().unwrap().name();
        assert_eq!(
            group,
            server.negotiated_key_exchange_group().unwrap().name()
        );
        (group, client.handshake_kind().unwrap())
    }

    fn connect(
        client: &Arc<rustls::ClientConfig>,
        server: &Arc<rustls::ServerConfig>,
    ) -> (rustls::ClientConnection, rustls::ServerConnection) {
        try_connect(client, server).unwrap()
    }

    fn try_connect(
        client: &Arc<rustls::ClientConfig>,
        server: &Arc<rustls::ServerConfig>,
    ) -> Result<(rustls::ClientConnection, rustls::ServerConnection), rustls::Error> {
        let name = ServerName::try_from(SERVER_NAME).unwrap();
        let mut client = rustls::ClientConnection::new(client.clone(), name).unwrap();
        let mut server = rustls::ServerConnection::new(server.clone()).unwrap();

        // Three round trips cover a HelloRetryRequest, and the extra ones deliver the tickets.
        let mut buf = Vec::new();
        for _ in 0..5 {
            buf.clear();
            client.write_tls(&mut buf).unwrap();
            let mut pending = buf.as_slice();
            while !pending.is_empty() {
                server.read_tls(&mut pending).unwrap();
                server.process_new_packets()?;
            }

            buf.clear();
            server.write_tls(&mut buf).unwrap();
            let mut pending = buf.as_slice();
            while !pending.is_empty() {
                client.read_tls(&mut pending).unwrap();
                client.process_new_packets()?;
            }
        }
        assert!(!client.is_handshaking() && !server.is_handshaking());

        Ok((client, server))
    }

    fn negotiated_group(client: KeyExchange, server: KeyExchange) -> NamedGroup {
        let client = client_tls(crypto_provider(client));
        handshake(&client, &server_tls(crypto_provider(server))).0
    }

    #[test]
    fn classical_offers_what_anemo_offered_before() {
        let groups = |key_exchange| -> Vec<NamedGroup> {
            let provider = crypto_provider(key_exchange);
            provider.kx_groups.iter().map(|g| g.name()).collect()
        };
        let before = [
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1,
        ];

        assert_eq!(groups(Classical), before);
        assert_eq!(
            groups(Hybrid),
            [NamedGroup::X25519MLKEM768, NamedGroup::X25519]
        );
    }

    #[test]
    fn key_exchange_defaults_to_hybrid() {
        let parse = |json| serde_json::from_str::<Config>(json).unwrap().key_exchange;

        assert_eq!(parse("{}").unwrap_or_default(), Hybrid);
        assert_eq!(parse(r#"{"key-exchange":"classical"}"#), Some(Classical));
    }

    #[test]
    fn hybrid_peers_negotiate_x25519mlkem768() {
        assert_eq!(negotiated_group(Hybrid, Hybrid), NamedGroup::X25519MLKEM768);
    }

    #[test]
    fn classical_peer_negotiates_x25519_in_either_direction() {
        for (client, server) in [(Hybrid, Classical), (Classical, Hybrid)] {
            let client = client_tls(crypto_provider(client));
            let server = server_tls(crypto_provider(server));
            assert_eq!(
                handshake(&client, &server),
                (NamedGroup::X25519, HandshakeKind::Full)
            );
        }
    }

    /// The group and the retry depend on the rustls version, see [`KeyExchange::Classical`].
    #[test]
    fn classical_peers_negotiate_a_classical_group() {
        let group = negotiated_group(Classical, Classical);
        let classical = crypto_provider(Classical);
        assert!(classical.kx_groups.iter().any(|g| g.name() == group));
    }

    /// Anemo up to 845a9b5 offers the default groups of rustls' ring provider, and sends a key
    /// share of the first. From 0.23.48 that is secp384r1, so its dials take a retry. Offering
    /// secp384r1 would avoid that, but from 0.23.49 clients that send X25519 would take one
    /// instead.
    #[test]
    fn old_anemo_with_a_newer_rustls_takes_a_retry_when_it_dials() {
        use rustls::crypto::aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519};

        let mut old = (*crypto_provider(Classical)).clone();
        old.kx_groups = vec![SECP384R1, X25519, SECP256R1];
        let old = Arc::new(old);
        let new = crypto_provider(Hybrid);

        assert_eq!(
            handshake(&client_tls(old.clone()), &server_tls(new.clone())),
            (NamedGroup::X25519, HandshakeKind::FullWithHelloRetryRequest)
        );
        assert_eq!(
            handshake(&client_tls(new), &server_tls(old)),
            (NamedGroup::X25519, HandshakeKind::Full)
        );
    }

    /// rustls keeps the last group per server name in its resumption store, and every peer of a
    /// network shares one server name. With resumption off there is no store, so a classical
    /// peer leaves no hint of its group that would cost the next hybrid peer a retry.
    #[test]
    fn classical_peer_leaves_no_group_hint() {
        let client = client_tls(crypto_provider(Hybrid));

        let classical = server_tls(crypto_provider(Classical));
        handshake(&client, &classical);

        let hybrid = server_tls(crypto_provider(Hybrid));
        assert_eq!(
            handshake(&client, &hybrid),
            (NamedGroup::X25519MLKEM768, HandshakeKind::Full)
        );
    }

    #[test]
    fn redial_runs_a_full_hybrid_handshake() {
        let client = client_tls(crypto_provider(Hybrid));
        let server = server_tls(crypto_provider(Hybrid));

        for _ in 0..2 {
            assert_eq!(
                handshake(&client, &server),
                (NamedGroup::X25519MLKEM768, HandshakeKind::Full)
            );
        }

        // No 0-RTT, so nothing is ever sent under resumption keys alone.
        assert!(!client.enable_early_data);
        assert_eq!(server.max_early_data_size, 0);
    }

    /// The PeerId is the Ed25519 public key, whatever backend builds the certificate.
    #[test]
    fn peer_id_for_a_fixed_key() {
        let keypair = ed25519::KeypairBytes {
            secret_key: [7; 32],
            public_key: None,
        };

        for name in [SERVER_NAME, PROBE_SERVER_NAME] {
            let (cert, _) = EndpointConfigBuilder::generate_cert(&keypair, name);
            let peer_id = crate::crypto::peer_id_from_certificate(&cert).unwrap();
            assert_eq!(
                hex::encode(peer_id.0),
                "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c"
            );
        }
    }

    /// Key of the cert the server and the client showed, each as the other side saw it.
    fn cert_keys(
        client: &Arc<rustls::ClientConfig>,
        server: &Arc<rustls::ServerConfig>,
    ) -> [CertKey; 2] {
        let (client, server) = connect(client, server);
        let cert_key = |certs: Option<&[CertificateDer<'static>]>| {
            crate::crypto::cert_key(&certs.unwrap()[0]).unwrap()
        };
        [
            cert_key(client.peer_certificates()),
            cert_key(server.peer_certificates()),
        ]
    }

    /// Each side has a separate key.
    #[test]
    fn peers_show_separate_key_certs() {
        let provider = crypto_provider(Hybrid);
        let (client, server) = (Node::with_auth_key(), Node::with_auth_key());
        client.record(&[&client, &server]);
        server.record(&[&client, &server]);

        let [server_seen, client_seen] =
            cert_keys(&client.client(provider.clone()), &server.server(provider));

        assert_eq!(server_seen, server.auth_cert_key());
        assert_eq!(client_seen, client.auth_cert_key());
    }

    /// The separate key is optional. A node without one still takes the cert of a peer that
    /// has one.
    #[test]
    fn node_without_a_separate_key_shows_its_peer_id_cert() {
        let provider = crypto_provider(Hybrid);
        let (with_key, without_key) = (Node::with_auth_key(), Node::new());
        with_key.record(&[&with_key]);
        without_key.record(&[&with_key]);

        let [server_seen, client_seen] = cert_keys(
            &without_key.client(provider.clone()),
            &with_key.server(provider.clone()),
        );
        assert_eq!(server_seen, with_key.auth_cert_key());
        assert_eq!(client_seen, without_key.peer_id_cert_key());

        let [server_seen, client_seen] = cert_keys(
            &with_key.client(provider.clone()),
            &without_key.server(provider),
        );
        assert_eq!(server_seen, without_key.peer_id_cert_key());
        assert_eq!(client_seen, with_key.auth_cert_key());
    }

    /// A resumed handshake would send no cert and reuse the one from the first handshake, which
    /// the records may no longer take. Each redial with the same configs runs in full and shows
    /// the certs the records ask for now.
    #[test]
    fn redial_shows_the_certs_of_the_current_records() {
        let provider = crypto_provider(Hybrid);
        let (client, server) = (Node::with_auth_key(), Node::with_auth_key());
        let client_tls = client.client(provider.clone());
        let server_tls = server.server(provider);

        let seen = || {
            let (client, server) = connect(&client_tls, &server_tls);
            let cert_key = |certs: Option<&[CertificateDer<'static>]>| {
                crate::crypto::cert_key(&certs.unwrap()[0]).unwrap()
            };
            (
                client.handshake_kind().unwrap(),
                [
                    cert_key(client.peer_certificates()),
                    cert_key(server.peer_certificates()),
                ],
            )
        };
        let peer_id_cert_keys = [server.peer_id_cert_key(), client.peer_id_cert_key()];
        let auth_cert_keys = [server.auth_cert_key(), client.auth_cert_key()];

        assert_eq!(seen(), (HandshakeKind::Full, peer_id_cert_keys.clone()));

        client.record(&[&client, &server]);
        server.record(&[&client, &server]);
        assert_eq!(seen(), (HandshakeKind::Full, auth_cert_keys));

        client.record(&[]);
        server.record(&[]);
        assert_eq!(seen(), (HandshakeKind::Full, peer_id_cert_keys));
    }

    #[test]
    fn authentication_defaults_to_separate_key() {
        let parse = |json| serde_json::from_str::<Config>(json).unwrap().authentication;

        assert_eq!(parse("{}").unwrap_or_default(), Authentication::SeparateKey);
        assert_eq!(
            parse(r#"{"authentication":"separate-key"}"#),
            Some(Authentication::SeparateKey)
        );
        assert_eq!(
            parse(r#"{"authentication":"peer-id-key"}"#),
            Some(Authentication::PeerIdKey)
        );
    }

    /// A `PeerIdKey` node lists Ed25519 only, like a peer from before ML-DSA-44. An ML-DSA-44
    /// key is not shown to it, so both sides end up on the certs of their PeerId keys whoever
    /// dials.
    #[test]
    fn peer_that_does_not_list_ml_dsa_44_gets_the_peer_id_cert() {
        let node = Node::with_auth_key();
        let peer_id_key = Node::with_authentication(Authentication::PeerIdKey);
        node.record(&[&node]);
        // Even with a key on record.
        peer_id_key.record(&[&node]);
        assert_eq!(
            ServerCertVerifier::supported_verify_schemes(&peer_id_key.verifier()),
            [SignatureScheme::ED25519]
        );
        let provider = crypto_provider(Hybrid);

        let [server_seen, client_seen] = cert_keys(
            &peer_id_key.client(provider.clone()),
            &node.server(provider.clone()),
        );
        assert_eq!(server_seen, node.peer_id_cert_key());
        assert_eq!(client_seen, peer_id_key.peer_id_cert_key());

        let [server_seen, client_seen] = cert_keys(
            &node.client(provider.clone()),
            &peer_id_key.server(provider),
        );
        assert_eq!(server_seen, peer_id_key.peer_id_cert_key());
        assert_eq!(client_seen, node.peer_id_cert_key());
    }

    /// We only ask for the cert of a separate key when the records could say whose it is: if
    /// some other peer has a key on record, or on a dial, the peer dialed.
    #[test]
    fn listed_schemes_follow_the_records() {
        use rustls::server::danger::ClientCertVerifier;
        use SignatureScheme::{ED25519, ML_DSA_44};

        let node = Node::with_auth_key();
        let (peer, other) = (Node::with_auth_key(), Node::new());
        let listed = || {
            let verifier = node.verifier();
            let as_server = ClientCertVerifier::supported_verify_schemes(&verifier);
            assert_eq!(
                as_server,
                ServerCertVerifier::supported_verify_schemes(&verifier)
            );
            as_server
        };
        let listed_dialing = |peer: &Node| {
            ExpectedCertVerifier(node.verifier(), peer.peer_id()).supported_verify_schemes()
        };

        assert_eq!(listed(), [ED25519]);
        node.record(&[&node]);
        assert_eq!(listed(), [ED25519]);
        assert_eq!(listed_dialing(&peer), [ED25519]);

        node.record(&[&node, &peer]);
        assert_eq!(listed(), [ED25519, ML_DSA_44]);
        assert_eq!(listed_dialing(&peer), [ED25519, ML_DSA_44]);
        assert_eq!(listed_dialing(&other), [ED25519]);
    }

    /// Our own records don't decide whether we show the cert of our separate key, so they may
    /// trail those of a peer that has our key on record, whoever dials.
    #[test]
    fn separate_key_cert_is_shown_before_our_records_have_it() {
        let provider = crypto_provider(Hybrid);
        let (node, peer) = (Node::with_auth_key(), Node::with_auth_key());
        peer.record(&[&node, &peer]);

        let [server_seen, client_seen] = cert_keys(
            &peer.client(provider.clone()),
            &node.server(provider.clone()),
        );
        assert_eq!(server_seen, node.auth_cert_key());
        assert_eq!(client_seen, peer.peer_id_cert_key());

        let [server_seen, client_seen] =
            cert_keys(&node.client(provider.clone()), &peer.server(provider));
        assert_eq!(server_seen, peer.peer_id_cert_key());
        assert_eq!(client_seen, node.auth_cert_key());
    }

    /// The peer does ML-DSA-44 with aws-lc-rs, like anemo at a42019f. It uses rustls' own signer
    /// and verifiers, and trusts our cert as its root.
    #[test]
    fn ml_dsa_44_handshakes_with_aws_lc_rs() {
        let node = Node::with_auth_key();
        let provider = crypto_provider(Hybrid);

        let key = KeyPair::generate_for(&rcgen::PKCS_ML_DSA_44).unwrap();
        let cert = CertificateParams::new(vec![SERVER_NAME.to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let chain = vec![cert.der().to_owned()];
        let peer_key = AuthPublicKey::MlDsa44(key.public_key_raw().to_vec().into());
        let key = || PrivateKeyDer::Pkcs8(key.serialize_der().into());
        let records = [(PeerId([1; 32]), peer_key.clone())];
        assert!(node.known_peers.set_auth_keys(records).is_empty());

        let mut roots = rustls::RootCertStore::empty();
        roots.add(auth_cert(&node)).unwrap();
        let roots = Arc::new(roots);

        let client_verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            roots.clone(),
            provider.clone(),
        )
        .build()
        .unwrap();
        let peer_server = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(chain.clone(), key())
            .unwrap();
        assert_eq!(
            cert_keys(&node.client(provider.clone()), &Arc::new(peer_server)),
            [CertKey::Auth(peer_key.clone()), node.auth_cert_key()]
        );

        let peer_client = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key())
            .unwrap();
        assert_eq!(
            cert_keys(&Arc::new(peer_client), &node.server(provider)),
            [node.auth_cert_key(), CertKey::Auth(peer_key)]
        );
    }

    /// A cert is public, so whoever shows it also has to sign the handshake with its key.
    #[test]
    fn separate_key_cert_shown_without_its_key_is_refused() {
        let provider = crypto_provider(Hybrid);
        let (owner, node) = (Node::with_auth_key(), Node::new());
        node.record(&[&owner]);
        let stolen = Arc::new(rustls::sign::SingleCertAndKey::from(CertifiedKey::new(
            vec![auth_cert(&owner)],
            Arc::new(PqKeyPair::ml_dsa_44(&[9; 32])),
        )));
        let bad_signature =
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature);

        let mut client = rustls::ClientConfig::clone(&owner.client(provider.clone()));
        client.client_auth_cert_resolver = stolen.clone();
        assert_eq!(
            try_connect(&Arc::new(client), &node.server(provider.clone())).unwrap_err(),
            bad_signature
        );

        let mut server = rustls::ServerConfig::clone(&owner.server(provider.clone()));
        server.cert_resolver = stolen;
        assert_eq!(
            try_connect(&node.client(provider), &Arc::new(server)).unwrap_err(),
            bad_signature
        );
    }

    #[test]
    fn cert_with_trailing_bytes_is_refused() {
        let node = Node::with_auth_key();
        let (peer_id_cert, _) = EndpointConfigBuilder::generate_cert(&node.keypair, SERVER_NAME);

        for cert in [peer_id_cert, auth_cert(&node)] {
            let mut cert = cert.to_vec();
            cert.push(0);
            assert!(crate::crypto::cert_key(&cert.into()).is_err());
        }
    }

    #[test]
    fn cert_of_another_scheme_is_refused() {
        let p256 = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = CertificateParams::new(vec![SERVER_NAME.to_owned()])
            .unwrap()
            .self_signed(&p256)
            .unwrap();

        assert!(crate::crypto::cert_key(cert.der()).is_err());
        let node = Node::new();
        node.record(&[&Node::with_auth_key()]);
        assert_eq!(accepts(&node, cert.der()), [false; 2]);
    }

    fn auth_cert(node: &Node) -> CertificateDer<'static> {
        let auth_private_key = node.auth_private_key.as_ref().unwrap();
        let key = EndpointConfigBuilder::generate_auth_cert(auth_private_key, SERVER_NAME);
        key.cert[0].clone()
    }

    /// Whether `node` takes `cert` from a server and from a client.
    fn accepts(node: &Node, cert: &CertificateDer<'_>) -> [bool; 2] {
        use rustls::server::danger::ClientCertVerifier;

        let verifier = node.verifier();
        let name = ServerName::try_from(SERVER_NAME).unwrap();
        let now = rustls::pki_types::UnixTime::now();
        [
            verifier
                .verify_server_cert(cert, &[], &name, &[], now)
                .is_ok(),
            verifier.verify_client_cert(cert, &[], now).is_ok(),
        ]
    }

    /// `PeerIdKey` is the rollback, so a cert for a separate key must not get through.
    #[test]
    fn peer_id_key_node_refuses_a_separate_key_cert() {
        let peer = Node::with_auth_key();
        let auth_cert = auth_cert(&peer);

        for (authentication, accepted) in [
            (Authentication::SeparateKey, true),
            (Authentication::PeerIdKey, false),
        ] {
            let node = Node::with_authentication(authentication);
            node.record(&[&peer]);
            assert_eq!(accepts(&node, &auth_cert), [accepted; 2]);
        }
    }

    /// A peer may show the cert of a separate key without us listing its scheme, and rustls lets
    /// it through to the verifier.
    #[test]
    fn separate_key_cert_is_refused_until_a_key_is_on_record() {
        let (node, peer) = (Node::new(), Node::with_auth_key());
        let auth_cert = auth_cert(&peer);

        assert_eq!(accepts(&node, &auth_cert), [false; 2]);
        node.record(&[]);
        assert_eq!(accepts(&node, &auth_cert), [false; 2]);
        node.record(&[&peer]);
        assert_eq!(accepts(&node, &auth_cert), [true; 2]);

        // A handshake that listed ML-DSA-44 may still be running when the last key goes away.
        node.record(&[]);
        assert_eq!(accepts(&node, &auth_cert), [true; 2]);
    }

    /// The cert is its own trust anchor, and its own signature is still checked.
    #[test]
    fn separate_key_cert_with_a_broken_self_signature_is_refused() {
        let (node, peer) = (Node::new(), Node::with_auth_key());
        node.record(&[&peer]);
        let mut auth_cert = auth_cert(&peer).to_vec();
        *auth_cert.last_mut().unwrap() ^= 1;

        assert_eq!(accepts(&node, &auth_cert.into()), [false; 2]);
    }
}
