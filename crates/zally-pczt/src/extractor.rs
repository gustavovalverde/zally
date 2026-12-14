//! `Extractor` role: pulls the final transaction out of a fully-authorized PCZT.

use pczt::roles::tx_extractor::TransactionExtractor;
use rand::{rand_core::UnwrapErr, rngs::SysRng};
use zally_core::{Network, TxId};
use zcash_proofs::prover::LocalTxProver;
use zcash_protocol::PoolType;

use crate::bytes::PcztBytes;
use crate::error::PcztError;

/// Final transaction bytes plus the network and txid the operator submits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedTransaction {
    /// Wire bytes for `Submitter::submit`.
    pub raw_bytes: Vec<u8>,
    /// ZIP-244 transaction identifier.
    pub tx_id: TxId,
    /// Network the transaction is for.
    pub network: Network,
}

/// Extracts a finalized PCZT into submittable transaction bytes.
///
/// Loads the Sapling verifying keys from the platform-default `ZcashParams` directory
/// via [`LocalTxProver::with_default_location`] only when the PCZT carries Sapling spends
/// or outputs, so extracting a transparent, Orchard, or Ironwood PCZT needs no parameter
/// files. Orchard and Ironwood verifying keys are generated on the fly by the upstream
/// extractor if needed.
#[derive(Debug, Default)]
pub struct Extractor;

impl Extractor {
    /// Constructs a new extractor.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Extracts the transaction.
    ///
    /// # Errors
    ///
    /// Returns [`PcztError::ProverUnavailable`] when the PCZT carries Sapling spends or outputs
    /// and the Sapling verifying keys cannot be loaded,
    /// [`PcztError::ParseFailed`] when the bytes are malformed, [`PcztError::NotFinalized`]
    /// when the PCZT lacks required authorizations, and [`PcztError::SerializeFailed`] when
    /// the extracted transaction fails to encode.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "extraction is single-use; consuming the bytes prevents accidental re-extraction"
    )]
    pub fn extract(&self, pczt: PcztBytes) -> Result<ExtractedTransaction, PcztError> {
        let network = pczt.network();
        let parsed = pczt.parse()?;

        let sapling_verifying_keys = if parsed.has_data_in_pool(PoolType::SAPLING) {
            let prover =
                LocalTxProver::with_default_location().ok_or(PcztError::ProverUnavailable)?;
            Some(prover.verifying_keys())
        } else {
            None
        };

        let mut extractor = TransactionExtractor::new(parsed);
        if let Some((spend_vk, output_vk)) = &sapling_verifying_keys {
            extractor = extractor.with_sapling(spend_vk, output_vk);
        }
        let tx = extractor
            .extract(UnwrapErr(SysRng))
            .map_err(|err| PcztError::NotFinalized {
                reason: format!("upstream extraction failed: {err:?}"),
            })?;

        let txid_bytes = *tx.txid().as_ref();
        let mut raw_bytes = Vec::new();
        tx.write(&mut raw_bytes)
            .map_err(|err| PcztError::SerializeFailed {
                reason: format!("transaction encode failed: {err}"),
            })?;

        Ok(ExtractedTransaction {
            raw_bytes,
            tx_id: TxId::from_bytes(txid_bytes),
            network,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extractor_rejects_malformed_pczt() {
        let extractor = Extractor::new();
        let outcome = extractor.extract(PcztBytes::from_serialized(
            vec![0_u8; 4],
            Network::regtest(),
        ));
        assert!(
            matches!(
                outcome,
                Err(PcztError::ParseFailed { .. } | PcztError::ProverUnavailable)
            ),
            "malformed PCZT (or missing params) must error, got {outcome:?}"
        );
    }
}
