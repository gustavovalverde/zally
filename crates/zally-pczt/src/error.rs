//! PCZT-role error vocabulary.

use zally_core::Network;

/// Error returned by [`crate::Creator`], [`crate::Prover`], [`crate::Redactor`], [`crate::Signer`],
/// [`crate::Combiner`], or [`crate::Extractor`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PcztError {
    /// PCZT bytes could not be decoded.
    ///
    /// `not_retryable`: a malformed PCZT fails the same way every time.
    #[error("PCZT parse failed: {reason}")]
    ParseFailed {
        /// Underlying decoder error.
        reason: String,
    },

    /// PCZT could not be re-serialised.
    ///
    /// `not_retryable`.
    #[error("PCZT serialization failed: {reason}")]
    SerializeFailed {
        /// Underlying encoder error.
        reason: String,
    },

    /// Network mismatch between the PCZT and the configured caller.
    ///
    /// `requires_operator`: configuration error.
    #[error("PCZT network mismatch: pczt={pczt_network:?}, configured={configured_network:?}")]
    NetworkMismatch {
        /// Network embedded in the PCZT.
        pczt_network: Network,
        /// Network the caller is configured for.
        configured_network: Network,
    },

    /// No spend in the PCZT can be signed by keys derivable from the supplied seed.
    ///
    /// `not_retryable`: the operator must supply the seed that controls these inputs.
    #[error("no keys derivable from the supplied seed match any of the PCZT's spends")]
    NoMatchingKeys,

    /// PCZT is not yet ready for the requested role.
    ///
    /// `requires_operator`: another role (signer, combiner) must run first.
    #[error("PCZT is not in the required state for this role: {reason}")]
    NotFinalized {
        /// Description of which finalisation step is missing.
        reason: String,
    },

    /// Two PCZTs disagree on inputs or outputs and cannot be combined.
    ///
    /// `not_retryable`: caller must reconcile the conflicting PCZTs upstream.
    #[error("PCZTs cannot be combined: {reason}")]
    CombineConflict {
        /// Description of the conflict.
        reason: String,
    },

    /// Posture varies per upstream cause.
    #[error("upstream PCZT error: {reason}")]
    UpstreamFailed {
        /// Underlying error description.
        reason: String,
        /// Whether retrying the same call may succeed.
        is_retryable: bool,
    },

    /// Sapling prover/verifying parameters are not available on disk.
    ///
    /// `requires_operator`: fix the Sapling spend/output parameter files the prover was
    /// configured with, or, when none were configured, download them into the
    /// platform-default `ZcashParams` directory.
    #[error(
        "Sapling parameters are not available; provide valid sapling-spend.params and \
         sapling-output.params at the configured paths or the platform-default location"
    )]
    ProverUnavailable,

    /// A Sapling spend still awaiting its signature was proven before export, so the signer
    /// copy cannot carry the witness the signer needs to check the spend's nullifier.
    ///
    /// `requires_operator`: export the copy for the signer before proving the PCZT.
    #[error(
        "Sapling spend {spend_index} was proven before it was signed; export the signer \
         copy before proving"
    )]
    SaplingSpendAlreadyProven {
        /// Index of the first such spend in the PCZT's Sapling bundle.
        spend_index: usize,
    },

    /// The Sapling bundle has the note material for proving but needs a spend key.
    /// Even a proven spend needs its key when another proof in the bundle is missing.
    ///
    /// `not_retryable`: an Updater must set the key, or the caller must prove with the seed
    /// that controls the spend.
    #[error(
        "Sapling spend {spend_index} lacks the proof-generation key required to prove the bundle"
    )]
    SaplingProofGenerationKeyMissing {
        /// Index of the first such spend in the PCZT's Sapling bundle.
        spend_index: usize,
    },
}

impl PcztError {
    /// A PCZT that breaks an invariant every upstream role checks before it starts.
    pub(crate) fn invalid_pczt(err: &pczt::ValidationError) -> Self {
        Self::UpstreamFailed {
            reason: format!("PCZT validation failed: {err:?}"),
            is_retryable: false,
        }
    }

    /// Whether the same call may succeed on retry.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::UpstreamFailed { is_retryable, .. } => *is_retryable,
            Self::ParseFailed { .. }
            | Self::SerializeFailed { .. }
            | Self::NetworkMismatch { .. }
            | Self::NoMatchingKeys
            | Self::SaplingProofGenerationKeyMissing { .. }
            | Self::NotFinalized { .. }
            | Self::CombineConflict { .. }
            | Self::ProverUnavailable
            | Self::SaplingSpendAlreadyProven { .. } => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pczt_error_retryable_match_complete() {
        let variants = [
            PcztError::ParseFailed { reason: "x".into() },
            PcztError::SerializeFailed { reason: "x".into() },
            PcztError::NetworkMismatch {
                pczt_network: Network::Mainnet,
                configured_network: Network::Testnet,
            },
            PcztError::NoMatchingKeys,
            PcztError::SaplingProofGenerationKeyMissing { spend_index: 0 },
            PcztError::NotFinalized { reason: "x".into() },
            PcztError::CombineConflict { reason: "x".into() },
            PcztError::UpstreamFailed {
                reason: "x".into(),
                is_retryable: false,
            },
            PcztError::ProverUnavailable,
            PcztError::SaplingSpendAlreadyProven { spend_index: 0 },
        ];
        for e in variants {
            let _ = e.is_retryable();
        }
    }
}
