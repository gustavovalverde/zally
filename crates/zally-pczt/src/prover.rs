//! `Prover` role: creates Sapling, Orchard, and Ironwood proofs for a PCZT.
//!
//! Orchard and Ironwood proofs, and Sapling output proofs, need no spending-key material, so
//! [`Prover::prove`] creates them without a seed. A Sapling spend proof needs the spend's
//! proof-generation key: [`Prover::prove_with_seed`] derives it from the account-zero ZIP-32
//! `UnifiedSpendingKey` before proving.
//!
//! Upstream Sapling proving creates the proof of every Sapling spend and output again once any
//! of them lacks one. Before creating any proof, both methods check the note material of every
//! Sapling spend and output, which no seed restores, and only then each spend's key.

use std::fmt;
use std::sync::OnceLock;

use pczt::roles::{
    prover::Prover as UpstreamProver,
    updater::Updater,
    verifier::{SaplingError as SaplingVerifierError, Verifier},
};
use rand::{rand_core::UnwrapErr, rngs::SysRng};
use sapling::pczt::{Bundle as SaplingBundle, ProverError as SaplingProverError, Spend};
use zally_core::Network;
use zally_keys::SeedMaterial;
use zcash_keys::keys::UnifiedSpendingKey;
use zcash_proofs::prover::LocalTxProver;

use crate::bytes::PcztBytes;
use crate::error::PcztError;
use crate::sapling_keys::owned_proof_generation_key;

static ORCHARD_PROVING_KEY_FIXED_POST_NU6_2: OnceLock<orchard::circuit::ProvingKey> =
    OnceLock::new();
static ORCHARD_PROVING_KEY_POST_NU6_3: OnceLock<orchard::circuit::ProvingKey> = OnceLock::new();
static IRONWOOD_PROVING_KEY: OnceLock<orchard::circuit::ProvingKey> = OnceLock::new();

/// Creates zero-knowledge proofs for a PCZT.
#[derive(Debug)]
pub struct Prover {
    network: Network,
}

impl Prover {
    /// Constructs a prover for `network`.
    #[must_use]
    pub fn new(network: Network) -> Self {
        Self { network }
    }

    /// Returns the network this prover is bound to.
    #[must_use]
    pub fn network(&self) -> Network {
        self.network
    }

    /// Creates required Sapling, Orchard, and Ironwood proofs without spending-key material.
    ///
    /// Use this on a machine that holds no seed. Orchard, Ironwood, and Sapling output proofs
    /// need no key. A Sapling spend proof needs the spend's proof-generation key, which this
    /// method never derives. When any Sapling spend or output lacks its proof, every Sapling
    /// spend and output is proven again, so each spend needs its key, including a spend that
    /// is already proven. A key removed by a redactor counts as missing. A PCZT whose Sapling
    /// proofs are all present needs no key.
    ///
    /// Before creating proofs, checks the Sapling anchor and the note material that proving
    /// reads from every Sapling spend and output. Only then does a spend without its key fail
    /// with [`PcztError::SaplingProofGenerationKeyMissing`]; prove such a PCZT with
    /// [`Prover::prove_with_seed`] instead. A spend that lacks note material as well as its key
    /// fails with [`PcztError::UpstreamFailed`], since no seed restores that material. The
    /// keys are then checked against each spend's nullifier and randomized verification key.
    /// The upstream prover checks witness paths against the anchor during proof creation.
    ///
    /// `requires_operator` when Sapling parameters are unavailable; `not_retryable` when a
    /// Sapling proof-generation key or note material is missing or inconsistent, the PCZT is
    /// malformed, or upstream proof creation rejects its contents.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "async surface matches the other zally-pczt role APIs and leaves room for scheduled proof creation"
    )]
    pub async fn prove(&self, pczt: PcztBytes) -> Result<PcztBytes, PcztError> {
        validate_network(&pczt, self.network)?;
        PcztBytes::from_pczt(create_required_proofs(pczt.parse()?, None)?, self.network)
    }

    /// Creates required Sapling, Orchard, and Ironwood proofs using keys derived from `seed`.
    ///
    /// Runs the checks of [`Prover::prove`], and derives keys only when a Sapling proof is
    /// missing, every Sapling spend and output carries the note material proving needs, and a
    /// spend lacks its key. Each such spend of a note the account received then gets the
    /// receiving scope's proof-generation key. A PCZT whose Sapling proofs are all present is
    /// proven without deriving any key, so a key removed by a redactor stays removed. A spend
    /// that still lacks its key, such as another key's spend or a dummy spend whose key was
    /// redacted, fails with [`PcztError::SaplingProofGenerationKeyMissing`] before any proof
    /// is created. Orchard and Ironwood proving use process-local proving-key caches.
    ///
    /// `requires_operator` when Sapling parameters are unavailable; `not_retryable` when a
    /// Sapling proof-generation key or note material is missing or inconsistent, the PCZT is
    /// malformed, or upstream proof creation rejects its contents.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "async surface matches the other zally-pczt role APIs and leaves room for scheduled proof creation"
    )]
    pub async fn prove_with_seed(
        &self,
        pczt: PcztBytes,
        seed: &SeedMaterial,
    ) -> Result<PcztBytes, PcztError> {
        validate_network(&pczt, self.network)?;
        PcztBytes::from_pczt(
            create_required_proofs(pczt.parse()?, Some((seed, self.network)))?,
            self.network,
        )
    }
}

fn create_required_proofs(
    pczt: pczt::Pczt,
    seed: Option<(&SeedMaterial, Network)>,
) -> Result<pczt::Pczt, PcztError> {
    let consensus_branch_id = *pczt.global().consensus_branch_id();
    let mut prover = UpstreamProver::new(pczt);
    let is_sapling_proving_required = prover.requires_sapling_proofs();
    if is_sapling_proving_required {
        let (mut pczt, is_spend_key_missing) = check_sapling_note_material(prover.finish())?;
        if is_spend_key_missing && let Some((seed, network)) = seed {
            pczt = add_sapling_proof_generation_keys(pczt, &account_spending_key(seed, network)?)?;
        }
        prover = UpstreamProver::new(check_sapling_spend_keys(pczt)?);
    }
    if prover.requires_orchard_proof() {
        prover = prover
            .create_orchard_proof(UnwrapErr(SysRng), orchard_proving_key(consensus_branch_id)?)
            .map_err(|err| PcztError::UpstreamFailed {
                reason: format!("orchard proof creation failed: {err:?}"),
                is_retryable: false,
            })?;
    }
    if prover.requires_ironwood_proof() {
        prover = prover
            .create_ironwood_proof(UnwrapErr(SysRng), ironwood_proving_key())
            .map_err(|err| PcztError::UpstreamFailed {
                reason: format!("ironwood proof creation failed: {err:?}"),
                is_retryable: false,
            })?;
    }
    if is_sapling_proving_required {
        let sapling_prover =
            LocalTxProver::with_default_location().ok_or(PcztError::ProverUnavailable)?;
        prover = prover
            .create_sapling_proofs(UnwrapErr(SysRng), &sapling_prover, &sapling_prover)
            .map_err(|err| PcztError::UpstreamFailed {
                reason: format!("sapling proof creation failed: {err:?}"),
                is_retryable: false,
            })?;
    }
    Ok(prover.finish())
}

/// Checks the Sapling anchor and the note material that upstream proving reads from every
/// spend and output, and reports whether any spend lacks its proof-generation key.
fn check_sapling_note_material(pczt: pczt::Pczt) -> Result<(pczt::Pczt, bool), PcztError> {
    let has_anchor = pczt.sapling().anchor().is_some();
    let mut is_spend_key_missing = false;
    let pczt = verify_sapling(pczt, |bundle| {
        if !has_anchor {
            return Err(PcztError::UpstreamFailed {
                reason: "sapling proof creation requires the bundle anchor".into(),
                is_retryable: false,
            });
        }
        for (output_index, output) in bundle.outputs().iter().enumerate() {
            output
                .verify_cv()
                .and_then(|()| output.verify_note_commitment())
                .map_err(|err| unprovable_sapling("output", output_index, &err))?;
        }
        for (spend_index, spend) in bundle.spends().iter().enumerate() {
            spend
                .verify_cv()
                .map_err(|err| unprovable_sapling("spend", spend_index, &err))?;
            if let Some(err) = missing_spend_note_material(spend) {
                return Err(unprovable_sapling("spend", spend_index, &err));
            }
        }
        is_spend_key_missing = bundle
            .spends()
            .iter()
            .any(|spend| spend.proof_generation_key().is_none());
        Ok(())
    })?;
    Ok((pczt, is_spend_key_missing))
}

/// Returns the first note field that upstream spend proving needs and `spend` lacks, besides
/// the value and value commitment trapdoor that [`Spend::verify_cv`] checks.
fn missing_spend_note_material(spend: &Spend) -> Option<SaplingProverError> {
    if spend.recipient().is_none() {
        Some(SaplingProverError::MissingRecipient)
    } else if spend.rseed().is_none() {
        Some(SaplingProverError::MissingRandomSeed)
    } else if spend.alpha().is_none() {
        Some(SaplingProverError::MissingSpendAuthRandomizer)
    } else if spend.witness().is_none() {
        Some(SaplingProverError::MissingWitness)
    } else {
        None
    }
}

/// Checks that every Sapling spend carries its proof-generation key and that the key matches
/// the spend's nullifier and randomized verification key.
fn check_sapling_spend_keys(pczt: pczt::Pczt) -> Result<pczt::Pczt, PcztError> {
    verify_sapling(pczt, |bundle| {
        if let Some(spend_index) = bundle
            .spends()
            .iter()
            .position(|spend| spend.proof_generation_key().is_none())
        {
            return Err(PcztError::SaplingProofGenerationKeyMissing { spend_index });
        }
        for (spend_index, spend) in bundle.spends().iter().enumerate() {
            spend
                .verify_nullifier(None)
                .and_then(|()| spend.verify_rk(None))
                .map_err(|err| unprovable_sapling("spend", spend_index, &err))?;
        }
        Ok(())
    })
}

fn verify_sapling(
    pczt: pczt::Pczt,
    check: impl FnOnce(&SaplingBundle) -> Result<(), PcztError>,
) -> Result<pczt::Pczt, PcztError> {
    Verifier::new(pczt)
        .with_sapling(|bundle| check(bundle).map_err(SaplingVerifierError::Custom))
        .map(Verifier::finish)
        .map_err(|err| match err {
            SaplingVerifierError::Custom(err) => err,
            SaplingVerifierError::Parser(err) => PcztError::ParseFailed {
                reason: format!("sapling bundle parse failed: {err:?}"),
            },
            SaplingVerifierError::Verifier(err) => PcztError::UpstreamFailed {
                reason: format!("sapling bundle verification failed: {err:?}"),
                is_retryable: false,
            },
        })
}

fn unprovable_sapling(kind: &str, index: usize, err: &impl fmt::Display) -> PcztError {
    PcztError::UpstreamFailed {
        reason: format!("sapling {kind} {index} cannot be proven: {err}"),
        is_retryable: false,
    }
}

fn account_spending_key(
    seed: &SeedMaterial,
    network: Network,
) -> Result<UnifiedSpendingKey, PcztError> {
    UnifiedSpendingKey::from_seed(
        &network.to_parameters(),
        seed.expose_secret(),
        zip32::AccountId::ZERO,
    )
    .map_err(|err| PcztError::UpstreamFailed {
        reason: format!("ZIP-32 derivation failed: {err}"),
        is_retryable: false,
    })
}

/// Gives each keyless spend of a note the account received its receiving scope's
/// proof-generation key. A spend without a recipient cannot be attributed and gets none.
fn add_sapling_proof_generation_keys(
    pczt: pczt::Pczt,
    usk: &UnifiedSpendingKey,
) -> Result<pczt::Pczt, PcztError> {
    Updater::new(pczt)
        .update_sapling_with(|mut updater| {
            let owned_keys = updater
                .bundle()
                .spends()
                .iter()
                .enumerate()
                .filter(|(_, spend)| {
                    spend.proof_generation_key().is_none() && spend.recipient().is_some()
                })
                .filter_map(|(index, spend)| {
                    owned_proof_generation_key(spend, usk.sapling()).map(|key| (index, key))
                })
                .collect::<Vec<_>>();

            for (index, proof_generation_key) in owned_keys {
                updater.update_spend_with(index, |mut spend_updater| {
                    spend_updater.set_proof_generation_key(proof_generation_key)
                })?;
            }

            Ok(())
        })
        .map_err(|err| PcztError::UpstreamFailed {
            reason: format!("sapling proof-generation key update failed: {err:?}"),
            is_retryable: false,
        })
        .map(Updater::finish)
}

/// Builds (and caches) the Orchard proving key for the circuit version `consensus_branch_id`
/// requires.
///
/// Orchard bundles built under different network upgrades require different, incompatible
/// circuits: the fixed post-NU6.2 circuit and the post-NU6.3 circuit produce distinct
/// proving/verifying keys, so a proof made with the wrong one is rejected by the upstream
/// prover outright. Refuses to prove under the insecure pre-NU6.2 circuit, which upstream
/// reserves for reconstructing historical verifying keys, never for creating new proofs.
fn orchard_proving_key(
    consensus_branch_id: u32,
) -> Result<&'static orchard::circuit::ProvingKey, PcztError> {
    use zcash_protocol::consensus::OrchardProtocolRevision;

    let branch_id =
        zcash_protocol::consensus::BranchId::try_from(consensus_branch_id).map_err(|reason| {
            PcztError::UpstreamFailed {
                reason: format!("unrecognized consensus branch id: {reason}"),
                is_retryable: false,
            }
        })?;
    let revision =
        branch_id
            .orchard_protocol_revision()
            .ok_or_else(|| PcztError::UpstreamFailed {
                reason: format!("consensus branch {branch_id:?} predates the Orchard protocol"),
                is_retryable: false,
            })?;

    match revision {
        OrchardProtocolRevision::InsecureV1 => Err(PcztError::UpstreamFailed {
            reason: "refusing to create an Orchard proof under the insecure pre-NU6.2 circuit"
                .into(),
            is_retryable: false,
        }),
        OrchardProtocolRevision::V2 => Ok(ORCHARD_PROVING_KEY_FIXED_POST_NU6_2.get_or_init(|| {
            orchard::circuit::ProvingKey::build(
                orchard::circuit::OrchardCircuitVersion::FixedPostNu6_2,
            )
        })),
        OrchardProtocolRevision::V3 => Ok(ORCHARD_PROVING_KEY_POST_NU6_3.get_or_init(|| {
            orchard::circuit::ProvingKey::build(orchard::circuit::OrchardCircuitVersion::PostNu6_3)
        })),
    }
}

/// Builds (and caches) the Ironwood proving key for the post-NU6.3 circuit.
fn ironwood_proving_key() -> &'static orchard::circuit::ProvingKey {
    IRONWOOD_PROVING_KEY.get_or_init(|| {
        orchard::circuit::ProvingKey::build(orchard::circuit::OrchardCircuitVersion::PostNu6_3)
    })
}

fn validate_network(pczt: &PcztBytes, configured: Network) -> Result<(), PcztError> {
    if pczt.network() == configured {
        Ok(())
    } else {
        Err(PcztError::mismatch(pczt.network(), configured))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zally_keys::Mnemonic;

    #[tokio::test]
    async fn prover_rejects_mismatched_network() {
        let prover = Prover::new(Network::Mainnet);
        let pczt = PcztBytes::from_serialized(vec![0_u8; 4], Network::Testnet);
        let mnemonic = Mnemonic::generate();
        let seed = SeedMaterial::from_mnemonic(&mnemonic, "");
        let outcome = prover.prove_with_seed(pczt, &seed).await;
        assert!(matches!(outcome, Err(PcztError::NetworkMismatch { .. })));
    }

    #[tokio::test]
    async fn seed_free_prover_rejects_mismatched_network() {
        let prover = Prover::new(Network::Mainnet);
        let pczt = PcztBytes::from_serialized(vec![0_u8; 4], Network::Testnet);
        let outcome = prover.prove(pczt).await;
        assert!(matches!(outcome, Err(PcztError::NetworkMismatch { .. })));
    }

    #[tokio::test]
    async fn seed_free_prover_rejects_malformed_pczt() {
        let prover = Prover::new(Network::Testnet);
        let pczt = PcztBytes::from_serialized(vec![0_u8; 4], Network::Testnet);
        let outcome = prover.prove(pczt).await;
        assert!(matches!(outcome, Err(PcztError::ParseFailed { .. })));
    }
}
