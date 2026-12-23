//! `Redactor` role: exports a copy of a PCZT for a trusted remote signer.

use pczt::Pczt;
use pczt::roles::{
    redactor::Redactor as UpstreamRedactor,
    updater::Updater,
    verifier::{SaplingError as SaplingVerifierError, Verifier},
};
use zally_core::Network;
use zcash_client_backend::data_api::wallet::{SignerView, redact_pczt_for_signer};

use crate::bytes::PcztBytes;
use crate::error::PcztError;

/// Exports copies of wallet PCZTs for remote signers.
///
/// Send only the copy to the signer. Keep the original in the wallet to combine
/// with the signed copy using [`crate::Combiner`] or to abandon the proposal.
#[derive(Debug)]
pub struct Redactor {
    network: Network,
}

impl Redactor {
    /// Constructs a redactor for `network`.
    #[must_use]
    pub fn new(network: Network) -> Self {
        Self { network }
    }

    /// Returns the network this redactor is bound to.
    #[must_use]
    pub fn network(&self) -> Network {
        self.network
    }

    /// Returns a copy of `pczt` that a trusted remote signer can verify and sign.
    ///
    /// Export the unsigned wallet proposal before proving it. The copy uses
    /// librustzcash's full signer view. It omits Orchard and Ironwood spend witnesses,
    /// dummy spend keys, and librustzcash's output metadata. It also removes Sapling
    /// proof-generation keys and all global proprietary entries, including the wallet's
    /// lock-owner token and the proposal metadata required for wallet extraction.
    ///
    /// Each Sapling spend that still needs a signature keeps its witness, which the
    /// signer needs to check the spend's nullifier. [`crate::Signer`] derives the
    /// matching proof-generation key from its own seed and does not return it. A signed
    /// Sapling spend keeps its signature but not its witness, and the signer leaves it
    /// unchanged.
    ///
    /// **Only share with a signer trusted with viewing authority.** The copy can
    /// include full viewing keys, derivation paths, spend randomizers, recipients,
    /// amounts, recovery keys, and the commitment-tree positions of unsigned Sapling
    /// notes. Custom input and output fields can survive. Redaction preserves existing
    /// proofs and signatures and does not prevent independent broadcast of a completed
    /// transaction.
    ///
    /// Keep the original to release the input locks or combine with the response
    /// before the wallet proves, extracts, and submits the payment.
    ///
    /// A different network tag returns [`PcztError::NetworkMismatch`] (`requires_operator`).
    /// A Sapling spend that is proven but unsigned returns
    /// [`PcztError::SaplingSpendAlreadyProven`] (`requires_operator`).
    /// Malformed bytes return [`PcztError::ParseFailed`] (`not_retryable`).
    pub fn export_for_signer(&self, pczt: &PcztBytes) -> Result<PcztBytes, PcztError> {
        if pczt.network() != self.network {
            return Err(PcztError::mismatch(pczt.network(), self.network));
        }
        let original = pczt.parse()?;
        let unsigned_sapling_witnesses = unsigned_sapling_spend_witnesses(original.clone())?;
        let signer_view =
            UpstreamRedactor::new(redact_pczt_for_signer(&original, SignerView::Full))
                .map_err(|err| PcztError::invalid_pczt(&err))?
                .redact_global_with(|mut global| global.clear_proprietary())
                .redact_sapling_with(|mut sapling| {
                    sapling.redact_spends(|mut spend| spend.clear_proof_generation_key());
                })
                .finish();
        let signer_view = Updater::new(signer_view)
            .map_err(|err| PcztError::invalid_pczt(&err))?
            .set_sapling_spend_witnesses(unsigned_sapling_witnesses)
            .map_err(|err| PcztError::UpstreamFailed {
                reason: format!("sapling witness update failed: {err:?}"),
                is_retryable: false,
            })?
            .finish();
        PcztBytes::from_pczt(signer_view, self.network)
    }
}

fn unsigned_sapling_spend_witnesses(
    pczt: Pczt,
) -> Result<Vec<(usize, sapling::MerklePath)>, PcztError> {
    let mut witnesses = Vec::new();
    Verifier::new(pczt)
        .map_err(|err| PcztError::invalid_pczt(&err))?
        .with_sapling(|bundle| {
            for (spend_index, spend) in bundle.spends().iter().enumerate() {
                if spend.spend_auth_sig().is_some() {
                    continue;
                }
                if spend.zkproof().is_some() {
                    return Err(SaplingVerifierError::Custom(spend_index));
                }
                if let Some(witness) = spend.witness() {
                    witnesses.push((spend_index, witness.clone()));
                }
            }
            Ok(())
        })
        .map_err(|err| match err {
            SaplingVerifierError::Custom(spend_index) => {
                PcztError::SaplingSpendAlreadyProven { spend_index }
            }
            SaplingVerifierError::Parser(err) => PcztError::ParseFailed {
                reason: format!("sapling bundle parse failed: {err:?}"),
            },
            SaplingVerifierError::Verifier(err) => PcztError::UpstreamFailed {
                reason: format!("sapling bundle verification failed: {err:?}"),
                is_retryable: false,
            },
        })?;
    Ok(witnesses)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NU5_BRANCH_ID: u32 = 0xC2D6_D0B4;
    const WALLET_METADATA_KEY: &str = "org.example.wallet/input-locks";

    fn pczt_with_global_metadata() -> Result<PcztBytes, Box<dyn std::error::Error>> {
        let created =
            pczt::roles::creator::Creator::new(NU5_BRANCH_ID, 100, 1, Some([0; 32]), Some([0; 32]))
                .map_err(|err| format!("{err:?}"))?
                .build()
                .map_err(|err| format!("{err:?}"))?;
        let with_metadata = pczt::roles::updater::Updater::new(created)
            .map_err(|err| format!("{err:?}"))?
            .update_global_with(|mut global| {
                global.set_proprietary(WALLET_METADATA_KEY.to_owned(), vec![0x42; 32]);
                global.set_proprietary(
                    "zcash_client_backend:proposal_info".to_owned(),
                    vec![1, 2, 3],
                );
            })
            .finish();
        Ok(PcztBytes::from_pczt(with_metadata, Network::regtest())?)
    }

    #[test]
    fn export_removes_global_metadata_and_keeps_the_original()
    -> Result<(), Box<dyn std::error::Error>> {
        let original = pczt_with_global_metadata()?;
        let retained_bytes = original.as_bytes().to_vec();

        let signer_copy = Redactor::new(Network::regtest()).export_for_signer(&original)?;

        assert_eq!(signer_copy.network(), Network::regtest());
        assert!(signer_copy.parse()?.global().proprietary().is_empty());
        assert_eq!(original.as_bytes(), retained_bytes.as_slice());
        assert_eq!(original.parse()?.global().proprietary().len(), 2);
        Ok(())
    }

    #[test]
    fn export_rejects_another_network() -> Result<(), Box<dyn std::error::Error>> {
        let original = pczt_with_global_metadata()?;
        let outcome = Redactor::new(Network::Mainnet).export_for_signer(&original);
        assert!(matches!(
            outcome,
            Err(PcztError::NetworkMismatch {
                pczt_network,
                configured_network: Network::Mainnet,
            }) if pczt_network == Network::regtest()
        ));
        Ok(())
    }

    #[test]
    fn export_rejects_malformed_bytes() {
        let malformed = PcztBytes::from_serialized(vec![0_u8; 16], Network::regtest());
        let outcome = Redactor::new(Network::regtest()).export_for_signer(&malformed);
        assert!(matches!(outcome, Err(PcztError::ParseFailed { .. })));
    }
}
