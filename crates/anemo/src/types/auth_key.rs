use bytes::Bytes;

/// A key a peer authenticates with that is not the Ed25519 key behind its
/// [`PeerId`](crate::PeerId). The variant names the signature scheme, so another scheme is a new
/// variant and not a new meaning for the same bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AuthPublicKey {
    /// ML-DSA-44 (FIPS 204) public key, 1312 bytes.
    MlDsa44(Bytes),
}

/// A node's private key to authenticate with, see [`AuthPublicKey`].
// ML-DSA-44 is the one scheme for now. To switch to ML-DSA-65, ML-DSA-87 or another scheme, add
// its variant here and in `AuthPublicKey`, its arms in `crypto.rs` and `config.rs`, and its entry
// in the verifier's lists in `crypto.rs`. Not Ed25519 though: a peer reads the key of an Ed25519
// cert as the PeerId.
#[derive(Clone)]
#[non_exhaustive]
pub enum AuthPrivateKey {
    /// ML-DSA-44 (FIPS 204) seed.
    MlDsa44([u8; 32]),
}

// Keeps the key out of logs.
impl std::fmt::Debug for AuthPrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MlDsa44(_) => f.write_str("MlDsa44(..)"),
        }
    }
}
