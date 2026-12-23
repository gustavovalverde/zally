//! `Prover` role: creates Sapling, Orchard, and Ironwood proofs for a PCZT.
//!
//! Orchard and Ironwood proofs, and Sapling output proofs, need no spending-key material, so
//! [`Prover::prove`] creates them without a seed. A Sapling spend proof needs the spend's
//! proof-generation key: [`Prover::prove_with_seed`] derives it from the account-zero ZIP-32
//! `UnifiedSpendingKey` before proving.
//!
//! Upstream Sapling proving creates the proof of every Sapling spend and output again once any
//! of them lacks one. Before creating any proof, both methods check every Sapling input that no
//! seed supplies, and only then whether a spend lacks its key. Sapling proving parameters load
//! only once those checks pass and a Sapling proof is about to be created.

use std::fmt;
use std::sync::OnceLock;

use pczt::roles::{
    prover::Prover as UpstreamProver,
    updater::Updater,
    verifier::{SaplingError as SaplingVerifierError, Verifier},
};
use rand::{rand_core::UnwrapErr, rngs::SysRng};
use sapling::keys::FullViewingKey;
use sapling::pczt::{Bundle as SaplingBundle, ProverError as SaplingProverError, Spend};
use sapling::zip32::ExtendedSpendingKey;
use sapling::{Anchor, Node, Note};
use zally_core::Network;
use zally_keys::SeedMaterial;
use zcash_keys::keys::UnifiedSpendingKey;
use zcash_proofs::prover::LocalTxProver;

use crate::bytes::PcztBytes;
use crate::error::PcztError;
use crate::sapling_keys::{
    SaplingSpendOwnership, sapling_spend_ownership, scope_full_viewing_key,
    scope_proof_generation_key,
};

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
    /// Constructs a prover for `network` that loads Sapling proving parameters from the
    /// platform-default parameter directory.
    #[must_use]
    pub fn new(network: Network) -> Self {
        Self { network }
    }

    /// Loads Sapling proving parameters by awaiting `load_sapling_prover` instead of reading
    /// the platform-default parameter directory.
    ///
    /// The returned prover calls `load_sapling_prover` and awaits its future only when it is
    /// about to create Sapling proofs, after every check passes, and never falls back to the
    /// default directory. A PCZT whose Sapling proofs are all present, one without Sapling
    /// spends or outputs, and one that fails a check load no parameters. When the future
    /// resolves to `None`, proving fails with [`PcztError::ProverUnavailable`]. Reading and
    /// checking the parameter files is blocking I/O, so the future should run it off the async
    /// runtime's worker threads.
    #[must_use]
    pub fn with_sapling_prover<F, Fut>(self, load_sapling_prover: F) -> ProverWithSaplingLoader<F>
    where
        F: Fn() -> Fut + Sync,
        Fut: Future<Output = Option<LocalTxProver>> + Send,
    {
        ProverWithSaplingLoader {
            prover: self,
            load_sapling_prover,
        }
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
    /// Before creating proofs, checks the Sapling anchor, the note material that proving reads
    /// from every Sapling spend and output, that the witness of each spend whose value is not
    /// zero roots to the anchor, and each proof-generation key a spend carries against the
    /// spend's nullifier and randomized verification key. A failed check returns
    /// [`PcztError::UpstreamFailed`], since no seed corrects it. Only then does a spend without
    /// its key fail with [`PcztError::SaplingProofGenerationKeyMissing`]; prove such a PCZT
    /// with [`Prover::prove_with_seed`] instead.
    ///
    /// `requires_operator` when Sapling parameters are unavailable; `not_retryable` when a
    /// Sapling proof-generation key, note material, or witness is missing or inconsistent, the
    /// PCZT is malformed, or upstream proof creation rejects its contents.
    pub async fn prove(&self, pczt: PcztBytes) -> Result<PcztBytes, PcztError> {
        self.create_proofs(pczt, None, async { LocalTxProver::with_default_location() })
            .await
    }

    /// Creates required Sapling, Orchard, and Ironwood proofs using keys derived from `seed`.
    ///
    /// Runs the checks of [`Prover::prove`], and derives keys only when a Sapling proof is
    /// missing, the PCZT passes those checks, and a spend lacks its key. Each such spend of a
    /// note the account received then gets the receiving scope's proof-generation key, once
    /// that key matches the spend's nullifier and randomized verification key. A spend that
    /// names the account in one key field and contradicts it in another fails with
    /// [`PcztError::UpstreamFailed`]. A PCZT whose Sapling proofs are all present is proven
    /// without deriving any key, so a key removed by a redactor stays removed. A spend that
    /// still lacks its key, such as another key's spend or a dummy spend whose key was
    /// redacted, fails with [`PcztError::SaplingProofGenerationKeyMissing`] before any proof
    /// is created. Orchard and Ironwood proving use process-local proving-key caches.
    ///
    /// `requires_operator` when Sapling parameters are unavailable; `not_retryable` when a
    /// Sapling proof-generation key, note material, or witness is missing or inconsistent, the
    /// PCZT is malformed, or upstream proof creation rejects its contents.
    pub async fn prove_with_seed(
        &self,
        pczt: PcztBytes,
        seed: &SeedMaterial,
    ) -> Result<PcztBytes, PcztError> {
        self.create_proofs(pczt, Some(seed), async {
            LocalTxProver::with_default_location()
        })
        .await
    }

    async fn create_proofs(
        &self,
        pczt: PcztBytes,
        seed: Option<&SeedMaterial>,
        sapling_prover: impl Future<Output = Option<LocalTxProver>> + Send,
    ) -> Result<PcztBytes, PcztError> {
        validate_network(&pczt, self.network)?;
        let seed = seed.map(|seed| (seed, self.network));
        PcztBytes::from_pczt(
            create_required_proofs(pczt.parse()?, seed, sapling_prover).await?,
            self.network,
        )
    }
}

/// A [`Prover`] that loads Sapling proving parameters through the loader passed to
/// [`Prover::with_sapling_prover`].
pub struct ProverWithSaplingLoader<F> {
    prover: Prover,
    load_sapling_prover: F,
}

impl<F> fmt::Debug for ProverWithSaplingLoader<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProverWithSaplingLoader")
            .field("prover", &self.prover)
            .finish_non_exhaustive()
    }
}

impl<F, Fut> ProverWithSaplingLoader<F>
where
    F: Fn() -> Fut + Sync,
    Fut: Future<Output = Option<LocalTxProver>> + Send,
{
    /// Runs [`Prover::prove`], awaiting the loader for Sapling proving parameters.
    ///
    /// `requires_operator` when the loader resolves to `None`; otherwise the postures of
    /// [`Prover::prove`].
    pub async fn prove(&self, pczt: PcztBytes) -> Result<PcztBytes, PcztError> {
        self.prover
            .create_proofs(pczt, None, self.sapling_prover())
            .await
    }

    /// Runs [`Prover::prove_with_seed`], awaiting the loader for Sapling proving parameters.
    ///
    /// `requires_operator` when the loader resolves to `None`; otherwise the postures of
    /// [`Prover::prove_with_seed`].
    pub async fn prove_with_seed(
        &self,
        pczt: PcztBytes,
        seed: &SeedMaterial,
    ) -> Result<PcztBytes, PcztError> {
        self.prover
            .create_proofs(pczt, Some(seed), self.sapling_prover())
            .await
    }

    async fn sapling_prover(&self) -> Option<LocalTxProver> {
        (self.load_sapling_prover)().await
    }
}

/// Creates the PCZT's missing proofs, awaiting `sapling_prover` only once every check passes
/// and a Sapling proof is about to be created.
async fn create_required_proofs(
    pczt: pczt::Pczt,
    seed: Option<(&SeedMaterial, Network)>,
    sapling_prover: impl Future<Output = Option<LocalTxProver>> + Send,
) -> Result<pczt::Pczt, PcztError> {
    let consensus_branch_id = *pczt.global().consensus_branch_id();
    let mut prover = UpstreamProver::new(pczt).map_err(|err| PcztError::invalid_pczt(&err))?;
    let is_sapling_proving_required = prover.requires_sapling_proofs();
    if is_sapling_proving_required {
        let (mut pczt, keyless_spend) = check_sapling_proving_inputs(prover.finish())?;
        if let Some(spend_index) = keyless_spend {
            let Some((seed, network)) = seed else {
                return Err(PcztError::SaplingProofGenerationKeyMissing { spend_index });
            };
            let usk = account_spending_key(seed, network)?;
            let sapling_key = usk.sapling().ok_or_else(|| PcztError::UpstreamFailed {
                reason: "the account has no Sapling spending key".to_owned(),
                is_retryable: false,
            })?;
            pczt = add_sapling_proof_generation_keys(pczt, sapling_key)?;
        }
        prover = UpstreamProver::new(pczt).map_err(|err| PcztError::invalid_pczt(&err))?;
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
        let sapling_prover = sapling_prover.await.ok_or(PcztError::ProverUnavailable)?;
        prover = prover
            .create_sapling_proofs(UnwrapErr(SysRng), &sapling_prover, &sapling_prover)
            .map_err(|err| PcztError::UpstreamFailed {
                reason: format!("sapling proof creation failed: {err:?}"),
                is_retryable: false,
            })?;
    }
    Ok(prover.finish())
}

/// Checks every Sapling proving input that no seed supplies.
///
/// Those are the anchor, the note material of every spend and output, each spend's witness,
/// and each proof-generation key a spend already carries. Returns the index of the first spend
/// that lacks its key.
fn check_sapling_proving_inputs(
    pczt: pczt::Pczt,
) -> Result<(pczt::Pczt, Option<usize>), PcztError> {
    let has_anchor = pczt.sapling().anchor().is_some();
    let mut keyless_spend = None;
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
            if !is_witness_rooted_at(spend, bundle.anchor()) {
                return Err(unprovable_sapling(
                    "spend",
                    spend_index,
                    &"its witness does not root to the bundle anchor",
                ));
            }
            if spend.proof_generation_key().is_some() {
                check_spend_key(spend, spend_index, None)?;
            } else {
                keyless_spend.get_or_insert(spend_index);
            }
        }
        Ok(())
    })?;
    Ok((pczt, keyless_spend))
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

/// Whether `spend`'s witness roots to `anchor`, which upstream proving requires of a spend
/// whose value is not zero. The proof of a zero-valued spend does not constrain its witness.
fn is_witness_rooted_at(spend: &Spend, anchor: &Anchor) -> bool {
    match (
        *spend.recipient(),
        *spend.value(),
        *spend.rseed(),
        spend.witness(),
    ) {
        (_, Some(amount_zat), _, _) if amount_zat.inner() == 0 => true,
        (Some(recipient), Some(amount_zat), Some(rseed), Some(witness)) => {
            let note = Note::from_parts(recipient, amount_zat, rseed);
            Anchor::from(witness.root(Node::from_cmu(&note.cmu()))) == *anchor
        }
        _ => false,
    }
}

/// Checks the proof-generation key of `spend`, or the key of `scope_viewing_key` for a spend
/// without one, against the spend's nullifier and randomized verification key.
fn check_spend_key(
    spend: &Spend,
    spend_index: usize,
    scope_viewing_key: Option<&FullViewingKey>,
) -> Result<(), PcztError> {
    spend
        .verify_nullifier(scope_viewing_key)
        .and_then(|()| spend.verify_rk(scope_viewing_key))
        .map_err(|err| unprovable_sapling("spend", spend_index, &err))
}

fn verify_sapling(
    pczt: pczt::Pczt,
    check: impl FnOnce(&SaplingBundle) -> Result<(), PcztError>,
) -> Result<pczt::Pczt, PcztError> {
    Verifier::new(pczt)
        .map_err(|err| PcztError::invalid_pczt(&err))?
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

/// Gives each keyless spend of a note the account received its receiving scope's key.
///
/// Each key is checked against its spend's nullifier and randomized verification key before it
/// is attached. A spend that names the account in one key field and contradicts it in another
/// fails. A spend that names no account key, such as another party's or a dummy spend, stays
/// keyless and fails as missing its key.
fn add_sapling_proof_generation_keys(
    pczt: pczt::Pczt,
    account_key: &ExtendedSpendingKey,
) -> Result<pczt::Pczt, PcztError> {
    let mut account_spend_keys = Vec::new();
    let pczt = verify_sapling(pczt, |bundle| {
        let mut unowned_spend = None;
        for (spend_index, spend) in bundle.spends().iter().enumerate() {
            if spend.proof_generation_key().is_some() {
                continue;
            }
            match sapling_spend_ownership(spend, account_key) {
                SaplingSpendOwnership::Account { scope: Some(scope) } => {
                    check_spend_key(
                        spend,
                        spend_index,
                        Some(&scope_full_viewing_key(account_key, scope)),
                    )?;
                    let proof_generation_key = scope_proof_generation_key(account_key, scope)
                        .ok_or_else(|| PcztError::UpstreamFailed {
                            reason: "sapling internal-scope key derivation failed".to_owned(),
                            is_retryable: false,
                        })?;
                    account_spend_keys.push((spend_index, proof_generation_key));
                }
                SaplingSpendOwnership::Inconsistent => {
                    return Err(PcztError::UpstreamFailed {
                        reason: format!(
                            "sapling spend {spend_index} names the account's keys but does not \
                             match them"
                        ),
                        is_retryable: false,
                    });
                }
                SaplingSpendOwnership::Foreign | SaplingSpendOwnership::Account { scope: None } => {
                    unowned_spend.get_or_insert(spend_index);
                }
            }
        }
        unowned_spend.map_or(Ok(()), |spend_index| {
            Err(PcztError::SaplingProofGenerationKeyMissing { spend_index })
        })
    })?;

    Updater::new(pczt)
        .map_err(|err| PcztError::invalid_pczt(&err))?
        .update_sapling_with(|mut updater| {
            for (index, proof_generation_key) in account_spend_keys {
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

    #[tokio::test]
    async fn rejected_pczts_load_no_sapling_parameters() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let load_count = Arc::new(AtomicUsize::new(0));
        let prover = Prover::new(Network::Testnet).with_sapling_prover({
            let load_count = Arc::clone(&load_count);
            move || {
                load_count.fetch_add(1, Ordering::SeqCst);
                async { None }
            }
        });
        let seed = SeedMaterial::from_mnemonic(&Mnemonic::generate(), "");
        let malformed = PcztBytes::from_serialized(vec![0_u8; 4], Network::Testnet);
        let foreign = PcztBytes::from_serialized(vec![0_u8; 4], Network::Mainnet);

        assert!(matches!(
            prover.prove(malformed.clone()).await,
            Err(PcztError::ParseFailed { .. })
        ));
        assert!(matches!(
            prover.prove_with_seed(malformed, &seed).await,
            Err(PcztError::ParseFailed { .. })
        ));
        assert!(matches!(
            prover.prove(foreign).await,
            Err(PcztError::NetworkMismatch { .. })
        ));
        assert_eq!(load_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            format!("{prover:?}"),
            "ProverWithSaplingLoader { prover: Prover { network: Testnet }, .. }"
        );
    }

    #[test]
    fn prover_stays_send_sync_and_unwind_safe() {
        fn assert_auto_traits<
            T: Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe,
        >() {
        }
        assert_auto_traits::<Prover>();
    }
}
