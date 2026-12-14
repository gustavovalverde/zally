//! PCZT roles bound to a `Wallet`.
//!
//! `Wallet::propose_pczt` builds an unsigned PCZT against the wallet's live notes.
//! `Wallet::prove_pczt` creates required zero-knowledge proofs, unsealing the seed only for
//! a Sapling spend that lacks its proof-generation key.
//! `Wallet::sign_pczt` authorizes a PCZT with the sealed seed.
//! `Wallet::extract_pczt` extracts a finalized PCZT and persists the transaction
//! in the wallet DB. `Wallet::extract_and_submit_pczt` additionally broadcasts it
//! via the supplied `Submitter`.
//!
//! Each role refuses a PCZT that can never be mined, such as one created before a network
//! upgrade activated, and releases its inputs. That verdict is safe only while this wallet is
//! the PCZT's sole broadcaster: a copy extracted and broadcast elsewhere may already be mined,
//! and recreating its payment would pay twice.

use zally_chain::Submitter;
use zally_core::{BlockHeight, Network, TxId};
use zally_pczt::{PcztBytes, PcztError, Prover, Signer};
use zally_storage::ProposalRejectionKind;

use crate::error::WalletError;
use crate::spend::{ProposalPlan, SendOutcome, storage_proposal_request};
use crate::wallet::Wallet;

impl Wallet {
    /// Builds an unsigned PCZT for `plan` against the wallet's live notes.
    ///
    /// Validates the same recipient/memo/fee guards as [`Wallet::propose`], then composes
    /// `propose_standard_transfer_to_address` and `create_pczt_from_proposal` inside the
    /// storage layer. When `target_expiry_height` is set, the caller-supplied value lands
    /// on `Global::expiry_height` before the upstream IO Finalizer runs, which is the only
    /// stage that can pin a value without invalidating the dummy spends the finalizer
    /// signs. A ZIP 318 canonical crossing takes its expiry from the ZIP 318 rolling window,
    /// so a target expiry for one fails with [`WalletError::ProposalRejected`] of kind
    /// [`ExpiryConflictsWithCanonicalCrossing`](ProposalRejectionKind::ExpiryConflictsWithCanonicalCrossing).
    /// The returned bytes carry the wallet's network and must be proven and authorized via
    /// [`Wallet::prove_pczt`] and [`Wallet::sign_pczt`] before submission.
    ///
    /// The wallet reserves inputs through the later of the PCZT's expiry and 100 blocks
    /// after its target height. An explicit expiry of zero keeps the inputs reserved
    /// indefinitely. Keep the original PCZT so you can complete or [abandon](Self::abandon_pczt)
    /// it. A verdict that the PCZT can never be mined also releases the inputs.
    ///
    /// `not_retryable` on validation failure or insufficient balance; `retryable` on
    /// transient I/O against the wallet database or on inputs locked by a concurrent
    /// proposal.
    pub async fn propose_pczt(
        &self,
        plan: ProposalPlan,
        target_expiry_height: Option<BlockHeight>,
    ) -> Result<PcztBytes, WalletError> {
        validate_proposal_plan(&plan, self.network())?;
        self.ensure_source_following()?;
        let raw = self
            .inner
            .storage
            .create_pczt(storage_proposal_request(&plan)?, target_expiry_height)
            .await
            .map_err(WalletError::from)?;
        Ok(PcztBytes::from_serialized(raw, self.network()))
    }

    /// Signs `pczt` with the seed unsealed from this wallet's `SeedSealing`.
    ///
    /// Derives the account-zero `UnifiedSpendingKey` and applies Sapling, Orchard, Ironwood,
    /// and transparent spend authorizations. Keeps prior shielded signatures for the combiner.
    /// Returns
    /// [`zally_pczt::PcztError::NoMatchingKeys`] when the wallet's seed cannot authorize any
    /// spend in the PCZT.
    ///
    /// A PCZT that can never be mined, such as one created before a network upgrade that has
    /// since activated, fails with [`WalletError::TransactionUnmineable`] before the seed is
    /// unsealed, and the inputs held for it are released.
    /// The verdict is safe only while this wallet is the PCZT's sole broadcaster.
    ///
    /// A wallet that tracks an imported UFVK fails with
    /// [`WalletError::SpendingKeyUnavailable`] before anything else, and keeps the PCZT's
    /// inputs held for the external signer.
    ///
    /// `not_retryable` on no-matching-keys, an unmineable PCZT, a missing spending key, or
    /// upstream signer error; `retryable` on transient sealing I/O.
    pub async fn sign_pczt(&self, pczt: &PcztBytes) -> Result<PcztBytes, WalletError> {
        let sealing = self.seed_sealing("sign_pczt")?;
        validate_pczt_network(pczt.network(), self.network())?;
        self.reject_unmineable_pczt(pczt).await?;
        let seed = sealing.unseal_seed().await.map_err(WalletError::from)?;
        let pczt_signer = Signer::new(self.network());
        let authorized = pczt_signer.sign_with_seed(pczt.clone(), &seed).await?;
        Ok(authorized)
    }

    /// Creates Sapling, Orchard, and Ironwood proofs for `pczt`, unsealing the seed only when
    /// a Sapling spend needs its proof-generation key.
    ///
    /// The wallet first calls [`Prover::prove`] without a seed. Orchard and Ironwood
    /// proofs require no spending key. If any Sapling spend or output lacks a proof,
    /// the prover rebuilds the entire Sapling bundle's proofs. Every Sapling spend
    /// then needs its proof-generation key, even one whose proof is present. The wallet
    /// verifies the note material, the witnesses of nonzero spends against the anchor,
    /// and any supplied keys before unsealing its seed to supply missing keys. A fully
    /// proven Sapling bundle keeps its redactions.
    ///
    /// Sapling proofs use the parameters the wallet's storage resolves through
    /// [`WalletStorage::resolve_sapling_prover`](zally_storage::WalletStorage::resolve_sapling_prover),
    /// such as the paths configured on `SqliteOptions`. The wallet loads them only when it
    /// creates a Sapling proof, after the checks above pass, so a PCZT whose Sapling proofs
    /// are all present, or one with no Sapling spends or outputs, needs no parameters.
    ///
    /// The returned PCZT remains unsigned unless it was already signed. For the local
    /// single-key path, call [`Wallet::prove_pczt`] and [`Wallet::sign_pczt`] before
    /// [`Wallet::extract_and_submit_pczt`]. Separating these roles keeps the API aligned
    /// with PCZT's distributed-proving model while still giving in-process embedders a
    /// complete path.
    ///
    /// A PCZT that can never be mined fails with [`WalletError::TransactionUnmineable`]
    /// before any proof is created, and the inputs held for it are released.
    /// The verdict is safe only while this wallet is the PCZT's sole broadcaster.
    ///
    /// If a Sapling spend needs a proof-generation key, a UFVK wallet reports
    /// [`WalletError::SpendingKeyUnavailable`] and keeps the inputs held. Have a trusted
    /// prover with the required key complete the proof before extraction.
    ///
    /// `requires_operator` with [`PcztError::ProverUnavailable`] when those parameters are
    /// missing or invalid, and the inputs stay held; `not_retryable` on malformed PCZT
    /// contents, an unmineable PCZT, or a missing spending key; `retryable` on transient
    /// sealing I/O.
    pub async fn prove_pczt(&self, pczt: &PcztBytes) -> Result<PcztBytes, WalletError> {
        validate_pczt_network(pczt.network(), self.network())?;
        self.reject_unmineable_pczt(pczt).await?;
        let storage = &self.inner.storage;
        let pczt_prover = Prover::new(self.network()).with_sapling_prover(move || async move {
            storage.resolve_sapling_prover().await.ok()
        });
        match pczt_prover.prove(pczt.clone()).await {
            Err(PcztError::SaplingProofGenerationKeyMissing { .. }) => {}
            proven => return Ok(proven?),
        }
        let seed = self
            .seed_sealing("prove_pczt")?
            .unseal_seed()
            .await
            .map_err(WalletError::from)?;
        let proven = pczt_prover.prove_with_seed(pczt.clone(), &seed).await?;
        Ok(proven)
    }

    /// Abandons a Zally-created PCZT and releases only the inputs reserved for it.
    ///
    /// Call this when a custody, proving, signing, or facilitator flow will not complete.
    /// The operation is idempotent. After extraction, abandoning a copy of the proposal
    /// cannot release inputs reserved for the transaction. Foreign PCZTs lack Zally's
    /// opaque lock-owner token and are rejected.
    ///
    /// `not_retryable` on malformed or foreign PCZTs; `retryable` on transient storage I/O.
    pub async fn abandon_pczt(&self, pczt: &PcztBytes) -> Result<(), WalletError> {
        validate_pczt_network(pczt.network(), self.network())?;
        self.inner
            .storage
            .abandon_pczt(pczt.as_bytes().to_vec())
            .await
            .map_err(WalletError::from)
    }

    pub(crate) async fn abandon_pczt_after_error(
        &self,
        pczt: &PcztBytes,
        role_error: WalletError,
    ) -> WalletError {
        match self.abandon_pczt(pczt).await {
            Ok(()) => role_error,
            Err(cleanup_error) => {
                tracing::error!(
                    target: "zally::wallet",
                    event = "pczt_role_failure_cleanup_failed",
                    %role_error,
                    %cleanup_error,
                    "PCZT role failed and its exact input locks could not be released"
                );
                cleanup_error
            }
        }
    }

    /// Extracts a finalized PCZT and persists its transaction without broadcasting it.
    ///
    /// This boundary is for embedders whose external facilitator or custody system owns
    /// submission. Extraction updates the wallet's sent-transaction state and retains the
    /// finalized PCZT as payment-disclosure source material. The returned transaction ID can
    /// be compared with the external submitter's response. SQLite preserves the reservation
    /// through the transaction's expiry across a birthday rebuild. The caller still owns
    /// submission.
    ///
    /// After rebuilding the same account, a reserved PCZT signed before the rebuild can
    /// still be extracted. SQLite checks the signing account and transaction ID before
    /// updating account references on a private copy. The retained PCZT stays unchanged.
    ///
    /// A PCZT that can never be mined fails with [`WalletError::TransactionUnmineable`]
    /// before its transaction is stored, and the inputs held for it are released.
    /// The verdict is safe only while this wallet is the PCZT's sole broadcaster.
    ///
    /// With `SQLite`, only a PCZT containing Sapling spends or outputs needs the Sapling
    /// parameter files for verification.
    ///
    /// `not_retryable` on malformed, incomplete, or unmineable PCZTs. Missing required
    /// parameters are `requires_operator`. Transient storage I/O is `retryable`.
    pub async fn extract_pczt(&self, pczt: &PcztBytes) -> Result<TxId, WalletError> {
        validate_pczt_network(pczt.network(), self.network())?;
        self.reject_unmineable_pczt(pczt).await?;
        let extracted = self
            .inner
            .storage
            .extract_and_store_pczt(pczt.as_bytes().to_vec())
            .await
            .map_err(WalletError::from)?;
        Ok(extracted.tx_id)
    }

    /// Extracts a finalized PCZT, persists the transaction in the wallet DB, and broadcasts
    /// it through `submitter`.
    ///
    /// The storage layer wraps `extract_and_store_transaction_from_pczt` so the wallet DB
    /// records the spend immediately; the returned `SendOutcome` carries the txid the
    /// submitter accepted after validating that it matches the extracted transaction id, and
    /// the fee the transaction pays, computed from the PCZT's input and output values.
    ///
    /// A PCZT that can never be mined fails with [`WalletError::TransactionUnmineable`]
    /// before its transaction is stored or submitted, and the inputs held for it are released.
    /// The verdict is safe only while this wallet is the PCZT's sole broadcaster.
    ///
    /// A node that keeps the transaction queued for verification past
    /// [`crate::WalletOptions::queued_broadcast_confirmation_ms`] fails the call with
    /// [`WalletError::BroadcastUnconfirmed`].
    ///
    /// `not_retryable` on malformed or unmineable PCZTs or submitter rejection. Missing
    /// parameters for Sapling verification are `requires_operator`, as for
    /// [`Wallet::extract_pczt`]. Transient submitter or storage I/O and
    /// [`WalletError::BroadcastUnconfirmed`] are `retryable`.
    pub async fn extract_and_submit_pczt(
        &self,
        pczt: &PcztBytes,
        submitter: &dyn Submitter,
    ) -> Result<SendOutcome, WalletError> {
        validate_pczt_network(pczt.network(), self.network())?;
        self.ensure_source_following()?;
        if submitter.network() != self.network() {
            return Err(WalletError::NetworkMismatch {
                storage: self.network(),
                requested: submitter.network(),
            });
        }
        self.reject_unmineable_pczt(pczt).await?;
        let prepared = self
            .inner
            .storage
            .extract_and_store_pczt(pczt.as_bytes().to_vec())
            .await
            .map_err(WalletError::from)?;
        self.submit_until_held(crate::spend::BroadcastAttempt {
            operation: "extract_and_submit_pczt.submit",
            submitter,
            raw_bytes: &prepared.raw_bytes,
            tx_id: prepared.tx_id,
            tx_expiry_height: prepared.tx_expiry_height,
        })
        .await?;
        Ok(SendOutcome {
            signed: crate::SignedPczt {
                tx_id: prepared.tx_id,
                fee_zat: prepared.fee_zat.unwrap_or_else(zally_core::Zatoshis::zero),
                tx_expiry_height: prepared.tx_expiry_height,
            },
            broadcast: crate::BroadcastOutcome {
                tx_id: prepared.tx_id,
                broadcast_at_height: BlockHeight::from(0),
            },
        })
    }
}

fn validate_proposal_plan(plan: &ProposalPlan, wallet_network: Network) -> Result<(), WalletError> {
    if plan.recipient.network() != wallet_network {
        return Err(WalletError::NetworkMismatch {
            storage: wallet_network,
            requested: plan.recipient.network(),
        });
    }
    if let Some(memo) = plan.memo.as_ref()
        && !matches!(memo, zally_core::Memo::Empty)
        && plan.recipient.is_transparent()
    {
        return Err(WalletError::MemoOnTransparentRecipient);
    }
    if plan.amount_zat.as_u64() == 0 {
        return Err(WalletError::ProposalRejected {
            kind: ProposalRejectionKind::Other,
            reason: "amount must be positive".into(),
        });
    }
    Ok(())
}

fn validate_pczt_network(
    pczt_network: Network,
    wallet_network: Network,
) -> Result<(), WalletError> {
    if pczt_network == wallet_network {
        Ok(())
    } else {
        Err(WalletError::NetworkMismatch {
            storage: wallet_network,
            requested: pczt_network,
        })
    }
}
