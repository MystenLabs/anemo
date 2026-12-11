mod address;
mod auth_key;
mod peer_id;
pub mod request;
pub mod response;

pub use address::Address;
pub use auth_key::{AuthPrivateKey, AuthPublicKey};
pub use peer_id::{ConnectionOrigin, Direction, PeerId};

pub use http::Extensions;
use quinn::ConnectionError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u16)]
pub enum Version {
    #[default]
    V1 = 1,
}

impl Version {
    pub fn new(version: u16) -> crate::Result<Self> {
        match version {
            1 => Ok(Version::V1),
            _ => Err(anyhow::anyhow!("invalid version {}", version)),
        }
    }

    pub fn to_u16(self) -> u16 {
        self as u16
    }
}

pub type HeaderMap = std::collections::HashMap<String, String>;

pub mod header {
    pub const CONTENT_TYPE: &str = "content-type";
    pub const STATUS_MESSAGE: &str = "status-message";
    /// Timeout in nanoseconds, encoded as an u64
    pub const TIMEOUT: &str = "timeout";
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerAffinity {
    /// Always attempt to maintain a connection with this Peer.
    High,
    /// Not proactively attempt to estlish a connection but always accept inbound connection requests.
    Allowed,
    /// Never attempt to maintain a connection with this Peer.
    /// Inbound connection requests from these Peers are rejected.
    Never,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerInfo {
    pub peer_id: PeerId,
    pub affinity: PeerAffinity,
    pub address: Vec<Address>,
    /// The key the peer authenticates with next to its `PeerId` key (see
    /// [`AuthPrivateKey::public_key`]), if we know it. A certificate of that key names no peer,
    /// so it stands for the one peer that has the key here, and for no one if none or several
    /// do. When set, the certificate of the peer's `PeerId` key alone is rejected. A connection
    /// that is already open is dropped at the next connectivity check if its certificate no
    /// longer stands for the peer.
    pub auth_public_key: Option<AuthPublicKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerEvent {
    NewPeer(PeerId),
    LostPeer(PeerId, DisconnectReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectReason {
    Requested,
    VersionMismatch,
    TransportError,
    ConnectionClosed,
    ApplicationClosed,
    Reset,
    TimedOut,
    LocallyClosed,
}

impl DisconnectReason {
    pub fn from_quinn_error(error: &ConnectionError) -> Self {
        match error {
            ConnectionError::VersionMismatch => DisconnectReason::VersionMismatch,
            ConnectionError::TransportError(_) => DisconnectReason::TransportError,
            ConnectionError::ConnectionClosed(_) => DisconnectReason::ConnectionClosed,
            ConnectionError::ApplicationClosed(_) => DisconnectReason::ApplicationClosed,
            ConnectionError::Reset => DisconnectReason::Reset,
            ConnectionError::TimedOut => DisconnectReason::TimedOut,
            ConnectionError::LocallyClosed => DisconnectReason::LocallyClosed,
            ConnectionError::CidsExhausted => DisconnectReason::TransportError,
        }
    }
}
