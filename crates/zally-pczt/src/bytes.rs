//! Serialised PCZT bytes plus the network they are bound to.

use std::fmt;

use zally_core::Network;

use crate::error::PcztError;

/// Serialised PCZT bytes plus the network they are bound to.
///
/// Every role wrapper validates the embedded network against the caller's configured network
/// before any signing or extraction work. Misrouted PCZTs are rejected before any secret
/// material is touched.
///
/// `Debug` output shows the network and byte count, never the bytes: a PCZT carries full
/// viewing keys, values, and recipients.
#[derive(Clone, Eq, PartialEq)]
pub struct PcztBytes {
    bytes: Vec<u8>,
    network: Network,
}

impl fmt::Debug for PcztBytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PcztBytes")
            .field("network", &self.network)
            .field("byte_count", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

impl PcztBytes {
    /// Wraps pre-serialised bytes plus their network.
    #[must_use]
    pub fn from_serialized(bytes: Vec<u8>, network: Network) -> Self {
        Self { bytes, network }
    }

    /// Returns the wire bytes for transport.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consumes the wrapper and returns the underlying bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Returns the network this PCZT is bound to.
    #[must_use]
    pub fn network(&self) -> Network {
        self.network
    }

    /// Parses the bytes into a [`pczt::Pczt`].
    pub fn parse(&self) -> Result<pczt::Pczt, PcztError> {
        pczt::Pczt::parse(&self.bytes).map_err(|err| PcztError::ParseFailed {
            reason: format!("{err:?}"),
        })
    }

    /// Wraps a freshly built `pczt::Pczt` for the given network.
    pub fn from_pczt(pczt: pczt::Pczt, network: Network) -> Result<Self, PcztError> {
        let bytes = pczt.serialize().map_err(|err| PcztError::SerializeFailed {
            reason: format!("{err:?}"),
        })?;
        Ok(Self { bytes, network })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pczt_bytes_round_trip_metadata() {
        let raw = vec![0_u8, 1, 2, 3];
        let pczt = PcztBytes::from_serialized(raw.clone(), Network::regtest());
        assert_eq!(pczt.as_bytes(), raw.as_slice());
        assert_eq!(pczt.network(), Network::regtest());
        assert_eq!(pczt.into_bytes(), raw);
    }

    #[test]
    fn debug_shows_the_byte_count_not_the_bytes() {
        let pczt = PcztBytes::from_serialized(vec![0xA5; 3], Network::regtest());
        let rendered = format!("{pczt:?}");
        assert!(rendered.contains("byte_count: 3"), "{rendered}");
        assert!(!rendered.contains("165, 165"), "{rendered}");
    }
}
