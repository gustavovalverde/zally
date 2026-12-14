//! Network-tagged ZIP-316 unified viewing keys.

use zally_core::{FailurePosture, Network};
use zcash_keys::encoding::{UnifiedDecodingError, UnifiedEncodingError};
use zcash_keys::keys::{UnifiedFullViewingKey, UnifiedIncomingViewingKey};

/// A ZIP-316 Unified Full Viewing Key bound to the network it encodes for.
///
/// A UFVK reveals every incoming and outgoing transaction of its account, so treat it as
/// sensitive. It never authorizes a spend. `Debug` prints only the network, and there is no
/// `Display`: [`Ufvk::encode`] is the only way to obtain the key text.
#[derive(Clone)]
pub struct Ufvk {
    network: Network,
    key: UnifiedFullViewingKey,
    encoding: String,
}

impl Ufvk {
    /// Binds `key` to `network`.
    ///
    /// # Errors
    ///
    /// [`ViewingKeyError::NotRepresentable`] when `key` has no ZIP-316 encoding.
    pub fn new(network: Network, key: UnifiedFullViewingKey) -> Result<Self, ViewingKeyError> {
        let encoding = key
            .encode(&network.to_parameters())
            .map_err(|err| not_representable(&err))?;
        Ok(Self {
            network,
            key,
            encoding,
        })
    }

    /// Parses a ZIP-316 UFVK string at any revision and checks that it encodes for `network`.
    ///
    /// # Errors
    ///
    /// [`ViewingKeyError::NetworkMismatch`] when the string encodes for another network, and
    /// [`ViewingKeyError::Malformed`] when it is not a valid UFVK.
    pub fn decode(network: Network, encoding: &str) -> Result<Self, ViewingKeyError> {
        let key = UnifiedFullViewingKey::decode(&network.to_parameters(), encoding)
            .map_err(|err| decoding_error(network, &err))?;
        Self::new(network, key)
    }

    /// Returns the ZIP-316 encoding: Revision 0 when it can represent the key, Revision 2
    /// otherwise.
    #[must_use]
    pub fn encode(&self) -> String {
        self.encoding.clone()
    }

    /// Returns the network this key encodes for.
    #[must_use]
    pub const fn network(&self) -> Network {
        self.network
    }

    /// Derives the Unified Incoming Viewing Key of this UFVK's external scope.
    ///
    /// # Errors
    ///
    /// [`ViewingKeyError::NotRepresentable`] when the derived key has no ZIP-316 encoding,
    /// for example because this build cannot interpret any of the UFVK's shielded items.
    pub fn derive_uivk(&self) -> Result<Uivk, ViewingKeyError> {
        Uivk::new(self.network, &self.key.to_unified_incoming_viewing_key())
    }
}

impl PartialEq for Ufvk {
    fn eq(&self, other: &Self) -> bool {
        self.network == other.network && self.encoding == other.encoding
    }
}

impl Eq for Ufvk {}

impl std::fmt::Debug for Ufvk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ufvk")
            .field("network", &self.network)
            .finish_non_exhaustive()
    }
}

/// A ZIP-316 Unified Incoming Viewing Key bound to the network it encodes for.
///
/// A UIVK reveals every payment its account receives, but not what the account spends.
/// `Debug` prints only the network, and there is no `Display`: [`Uivk::encode`] is the only
/// way to obtain the key text.
#[derive(Clone, PartialEq, Eq)]
pub struct Uivk {
    network: Network,
    encoding: String,
}

impl Uivk {
    fn new(network: Network, key: &UnifiedIncomingViewingKey) -> Result<Self, ViewingKeyError> {
        let encoding = key
            .encode(&network.to_parameters())
            .map_err(|err| not_representable(&err))?;
        Ok(Self { network, encoding })
    }

    /// Parses a ZIP-316 UIVK string at any revision and checks that it encodes for `network`.
    ///
    /// # Errors
    ///
    /// [`ViewingKeyError::NetworkMismatch`] when the string encodes for another network, and
    /// [`ViewingKeyError::Malformed`] when it is not a valid UIVK.
    pub fn decode(network: Network, encoding: &str) -> Result<Self, ViewingKeyError> {
        let key = UnifiedIncomingViewingKey::decode(&network.to_parameters(), encoding)
            .map_err(|err| decoding_error(network, &err))?;
        Self::new(network, &key)
    }

    /// Returns the ZIP-316 encoding: Revision 0 when it can represent the key, Revision 2
    /// otherwise.
    #[must_use]
    pub fn encode(&self) -> String {
        self.encoding.clone()
    }

    /// Returns the network this key encodes for.
    #[must_use]
    pub const fn network(&self) -> Network {
        self.network
    }
}

impl std::fmt::Debug for Uivk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Uivk")
            .field("network", &self.network)
            .finish_non_exhaustive()
    }
}

/// Error returned when a [`Ufvk`] or [`Uivk`] cannot be built, decoded, or derived.
///
/// No variant carries key material.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ViewingKeyError {
    /// The string is not a valid ZIP-316 viewing key of the requested kind.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; the caller must supply a different string.
    #[error("viewing key is not a valid ZIP-316 encoding: {reason}")]
    Malformed {
        /// Parser diagnostic, without the key text.
        reason: String,
    },

    /// The string encodes a viewing key for a network other than `requested`.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; the caller must supply a key for the
    /// requested network.
    #[error("viewing key encodes for a different network than {requested:?}")]
    NetworkMismatch {
        /// Network the caller asked for.
        requested: Network,
    },

    /// The key has no ZIP-316 encoding at any supported revision.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; encoding is deterministic.
    #[error("viewing key has no ZIP-316 encoding: {reason}")]
    NotRepresentable {
        /// Encoder diagnostic, without key material.
        reason: String,
    },
}

impl ViewingKeyError {
    /// Operator-facing posture describing what the consumer may do.
    #[must_use]
    pub const fn posture(&self) -> FailurePosture {
        match self {
            Self::Malformed { .. }
            | Self::NetworkMismatch { .. }
            | Self::NotRepresentable { .. } => FailurePosture::NotRetryable,
        }
    }

    /// Whether the same call may succeed on retry.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        self.posture().allows_retry()
    }
}

fn not_representable(err: &UnifiedEncodingError) -> ViewingKeyError {
    ViewingKeyError::NotRepresentable {
        reason: err.to_string(),
    }
}

fn decoding_error(requested: Network, err: &UnifiedDecodingError) -> ViewingKeyError {
    if let UnifiedDecodingError::NetworkMismatch { .. } = err {
        ViewingKeyError::NetworkMismatch { requested }
    } else {
        ViewingKeyError::Malformed {
            reason: err.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mnemonic::Mnemonic;
    use crate::seed_material::SeedMaterial;
    use crate::ufvk::{KeyDerivationError, derive_ufvk};

    #[derive(Debug, thiserror::Error)]
    enum TestError {
        #[error(transparent)]
        Derivation(#[from] KeyDerivationError),
        #[error(transparent)]
        ViewingKey(#[from] ViewingKeyError),
    }

    fn seeded_ufvk(network: Network) -> Result<Ufvk, TestError> {
        let seed = SeedMaterial::from_mnemonic(&Mnemonic::generate(), "");
        let key = derive_ufvk(network, &seed, zip32::AccountId::ZERO)?;
        Ok(Ufvk::new(network, key)?)
    }

    #[test]
    fn encodings_use_the_zip316_prefix_of_their_network() -> Result<(), TestError> {
        let cases = [
            (Network::Mainnet, "uview1", "uivk1"),
            (Network::Testnet, "uviewtest1", "uivktest1"),
            (Network::regtest(), "uviewregtest1", "uivkregtest1"),
        ];
        for (network, full_key_prefix, incoming_key_prefix) in cases {
            let full_key = seeded_ufvk(network)?;
            let incoming_key = full_key.derive_uivk()?;
            assert!(
                full_key.encode().starts_with(full_key_prefix),
                "{network:?} UFVK prefix"
            );
            assert!(
                incoming_key.encode().starts_with(incoming_key_prefix),
                "{network:?} UIVK prefix"
            );
            assert_eq!(full_key.network(), network);
            assert_eq!(incoming_key.network(), network);
        }
        Ok(())
    }

    #[test]
    fn decode_round_trips_the_encoding() -> Result<(), TestError> {
        let network = Network::regtest();
        let full_key = seeded_ufvk(network)?;
        let incoming_key = full_key.derive_uivk()?;

        assert_eq!(Ufvk::decode(network, &full_key.encode())?, full_key);
        assert_eq!(Uivk::decode(network, &incoming_key.encode())?, incoming_key);
        assert_eq!(
            Ufvk::decode(network, &full_key.encode())?.derive_uivk()?,
            incoming_key,
            "a decoded UFVK derives the same UIVK"
        );
        Ok(())
    }

    #[test]
    fn decode_rejects_another_network() -> Result<(), TestError> {
        let full_key = seeded_ufvk(Network::regtest())?;
        let incoming_key = full_key.derive_uivk()?;
        for requested in [Network::Mainnet, Network::Testnet] {
            assert_eq!(
                Ufvk::decode(requested, &full_key.encode()),
                Err(ViewingKeyError::NetworkMismatch { requested })
            );
            assert_eq!(
                Uivk::decode(requested, &incoming_key.encode()),
                Err(ViewingKeyError::NetworkMismatch { requested })
            );
        }
        Ok(())
    }

    #[test]
    fn decode_rejects_the_other_key_kind_and_garbage() -> Result<(), TestError> {
        let network = Network::regtest();
        let full_key = seeded_ufvk(network)?;
        let incoming_key = full_key.derive_uivk()?;

        let full_key_from_incoming_text = Ufvk::decode(network, &incoming_key.encode());
        let incoming_key_from_full_text = Uivk::decode(network, &full_key.encode());
        let garbage = Ufvk::decode(network, "uviewregtest1notakey");
        for outcome in [
            full_key_from_incoming_text.map(|_| ()),
            incoming_key_from_full_text.map(|_| ()),
            garbage.map(|_| ()),
        ] {
            let Err(err) = outcome else {
                return Err(TestError::ViewingKey(ViewingKeyError::Malformed {
                    reason: "decode accepted an invalid UFVK or UIVK".to_owned(),
                }));
            };
            assert!(matches!(err, ViewingKeyError::Malformed { .. }));
            assert!(!err.is_retryable());
        }
        Ok(())
    }

    #[test]
    fn debug_and_errors_omit_key_text() -> Result<(), TestError> {
        let network = Network::regtest();
        let full_key = seeded_ufvk(network)?;
        let incoming_key = full_key.derive_uivk()?;
        let full_key_text = full_key.encode();
        let incoming_key_text = incoming_key.encode();

        let rendered = [
            format!("{full_key:?}"),
            format!("{incoming_key:?}"),
            format!("{:?}", Uivk::decode(network, &full_key_text)),
            format!("{:?}", Ufvk::decode(Network::Mainnet, &full_key_text)),
        ];
        let key_fragments = [
            full_key_text.get(20..60).unwrap_or_default(),
            incoming_key_text.get(20..60).unwrap_or_default(),
        ];
        for text in rendered {
            for fragment in key_fragments {
                assert!(
                    !fragment.is_empty() && !text.contains(fragment),
                    "rendered output must not carry key text"
                );
            }
        }
        Ok(())
    }
}
