//! Operator-facing wallet error.

use zally_chain::{ChainSourceError, FailurePosture, SubmitterError, UnmineableReason};
use zally_core::{BlockHeight, Network, TxId, Zatoshis};
use zally_keys::{KeyDerivationError, SealingError, ViewingKeyError};
use zally_pczt::{PaymentDisclosureExportError, PcztError};
use zally_storage::{AccountKind, ProposalRejectionKind, StorageError};

use crate::pending_receive::MempoolTransactionDefect;

/// Error returned by [`crate::Wallet`] operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WalletError {
    /// A `SeedSealing` operation failed.
    #[error("seed sealing error: {0}")]
    Sealing(#[from] SealingError),

    /// A `WalletStorage` operation failed.
    #[error("storage error: {0}")]
    Storage(StorageError),

    /// Key derivation failed.
    #[error("key derivation error: {0}")]
    KeyDerivation(#[from] KeyDerivationError),

    /// `Wallet::open` was called but no sealed seed exists.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]: a human provisions the seed (or runs
    /// `Wallet::create` for first-time bootstrap); no retry conjures one.
    #[error("no sealed seed found for wallet")]
    NoSealedSeed,

    /// `Wallet::create` was called but an account already exists.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: switch to `Wallet::open`.
    #[error("an account already exists at this wallet location")]
    AccountAlreadyExists,

    /// No account in storage matches the supplied account identifier or seed.
    ///
    /// [`FailurePosture::RequiresOperator`]. Check that the identifier or seed belongs to this wallet.
    #[error("no matching account in wallet storage")]
    AccountNotFound,

    /// The storage's network does not match the wallet's requested network.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]: configuration mismatch.
    #[error("network mismatch: storage={storage:?}, requested={requested:?}")]
    NetworkMismatch {
        /// Network the storage was opened for.
        storage: Network,
        /// Network passed to `Wallet::create` or `Wallet::open`.
        requested: Network,
    },

    /// A chain-source operation failed. Posture follows the inner [`ChainSourceError`].
    #[error("chain source error: {0}")]
    ChainSource(#[from] ChainSourceError),

    /// A submitter operation failed. Posture follows the inner [`SubmitterError`].
    #[error("submitter error: {0}")]
    Submitter(#[from] SubmitterError),

    /// A memo was provided for a transparent recipient.
    ///
    /// Also returned for a Unified Address whose only receiver is transparent, which is
    /// paid through that receiver.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: ZIP-302 prohibits memos on transparent
    /// outputs.
    #[error("memos are not permitted on transparent recipients (ZIP-302)")]
    MemoOnTransparentRecipient,

    /// A TEX recipient was paid from a proposal containing shielded inputs.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: ZIP-320 requires an all-transparent input set
    /// when paying a TEX recipient.
    #[error("TEX recipients (ZIP-320) require an all-transparent input set")]
    ShieldedInputsOnTexRecipient,

    /// The wallet does not have enough spendable balance for the requested reservation or
    /// send.
    ///
    /// librustzcash rejecting a proposal for insufficient funds also surfaces here, never as
    /// [`WalletError::ProposalRejected`].
    ///
    /// Posture: [`FailurePosture::NotRetryable`] until balance is replenished.
    #[error("insufficient spendable balance: requested {requested_zat}, spendable {spendable_zat}")]
    InsufficientBalance {
        /// Value the call needed: the reservation amount, or the payment total plus fee.
        requested_zat: Zatoshis,
        /// Spendable balance at the time of the check.
        spendable_zat: Zatoshis,
    },

    /// A ZIP-321 payment-request URI could not be parsed.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: the caller must fix the URI.
    #[error("payment request parse failed: {reason}")]
    PaymentRequestParseFailed {
        /// Underlying parser error.
        reason: String,
    },

    /// The proposal or its transaction could not be built.
    ///
    /// `kind` says what the caller can do next, for example retry when a concurrent proposal
    /// locked a selected input, or retry without a target expiry height. Insufficient funds
    /// surface as [`WalletError::InsufficientBalance`] instead.
    ///
    /// Posture follows [`ProposalRejectionKind::posture`].
    #[error("proposal rejected ({kind:?}): {reason}")]
    ProposalRejected {
        /// Why the proposal was rejected.
        kind: ProposalRejectionKind,
        /// Underlying error description.
        reason: String,
    },

    /// The submission did not produce an `Accepted`, `Duplicate`, or `Queued` outcome. The
    /// submitter returned `Rejected` with the carried typed reason and operator-facing
    /// detail.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: retrying the same bytes will not change
    /// the outcome.
    #[error("submission rejected ({reason:?}): {detail}")]
    SubmissionRejected {
        /// Typed rejection reason from the upstream node.
        reason: zally_chain::RejectionReason,
        /// Operator-facing detail describing the rejection.
        detail: String,
    },

    /// The transaction or PCZT can never be mined: it expired, or it was signed for a
    /// consensus branch or with a version that the next block does not accept, for example
    /// because a network upgrade activated after it was created.
    ///
    /// Signatures commit to the consensus branch, so signing it again cannot repair it:
    /// recreate it from a new proposal. Before returning, the wallet released the inputs it
    /// held for a PCZT it created. For a PCZT, the verdict assumes this wallet is its sole
    /// broadcaster; a copy broadcast elsewhere may already be mined.
    ///
    /// Posture: [`FailurePosture::NotRetryable`].
    #[error("transaction can never be mined ({reason}); recreate it, do not sign it again")]
    TransactionUnmineable {
        /// Why the transaction can never be mined.
        reason: UnmineableReason,
    },

    /// A success-kind submitter response named a transaction other than the bytes submitted.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]: the submitter contract is inconsistent
    /// and must be corrected before the wallet can safely report success.
    #[error("submitter transaction id mismatch: expected {expected}, returned {returned}")]
    SubmittedTransactionIdMismatch {
        /// Transaction identifier derived from the submitted bytes.
        expected: TxId,
        /// Transaction identifier returned by the submitter.
        returned: TxId,
    },

    /// A PCZT role (Creator, Prover, Signer, Combiner, Extractor) returned an error.
    ///
    /// Posture follows the underlying [`PcztError`].
    #[error("pczt error: {0}")]
    Pczt(#[from] PcztError),

    /// Payment-disclosure export from retained PCZT material failed.
    ///
    /// Posture follows the inner [`PaymentDisclosureExportError`].
    #[error("payment-disclosure export error: {0}")]
    PaymentDisclosureExport(#[from] PaymentDisclosureExportError),

    /// No finalized PCZT source was retained for the requested transaction.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: the same transaction cannot be disclosed by
    /// this wallet unless source material is restored from an operator backup.
    #[error("no finalized PCZT source retained for transaction {transaction_id}")]
    PaymentDisclosureSourceMissing {
        /// Transaction that lacks retained disclosure source material.
        transaction_id: zally_core::TxId,
    },

    /// The wallet's circuit breaker is open and short-circuited the call. The breaker
    /// re-closes after its cooldown expires or after a half-open probe succeeds.
    ///
    /// Posture: [`FailurePosture::Retryable`]: callers may try again after the cooldown.
    #[error("wallet circuit breaker is open; failures exceeded the configured threshold")]
    CircuitBroken {
        /// Operation that observed the open circuit.
        operation: &'static str,
    },

    /// The caller-supplied `target_expiry_height` is at or below the wallet's visible tip,
    /// so any signed transaction would already be past its allowed expiry window.
    ///
    /// Posture: [`FailurePosture::NotRetryable`] until the caller picks a fresh height
    /// (typically after observing a new tip).
    #[error(
        "target_expiry_height={target:?} is at or below the wallet's visible tip={visible_tip:?}"
    )]
    TargetExpiryStale {
        /// Height the caller asked the wallet to commit to.
        target: BlockHeight,
        /// Visible tip the wallet had recorded at the time of the call.
        visible_tip: BlockHeight,
    },

    /// The signed transaction's `expiry_height` does not match the caller-supplied
    /// `target_expiry_height`.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]: indicates a bug in the PCZT Updater
    /// step or an unexpected upstream mutation; the caller should not retry the same plan
    /// blindly.
    #[error(
        "signed transaction expiry_height={signed:?} does not match target_expiry_height={target:?}"
    )]
    TargetExpiryMismatch {
        /// Height the caller asked the wallet to commit to.
        target: BlockHeight,
        /// Height the wallet actually signed.
        signed: BlockHeight,
    },

    /// The wallet's full note-commitment tree root disagrees with the chain's tree state at
    /// `height`: the wallet assembled a corrupt tree, and any spend anchored on it would be
    /// rejected by the network. The sync driver treats this as its cue to rewind below the
    /// divergence and ultimately rebuild derived state from the birthday.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: re-issuing the same scan reproduces the
    /// same corrupt tree.
    #[error("wallet commitment-tree roots diverge from the chain at height {height:?}")]
    TreeRootsDiverged {
        /// Height whose chain tree state disagreed with the wallet's roots.
        height: BlockHeight,
    },

    /// A scan chunk reached storage and the wallet never compared its commitment-tree roots
    /// against the chain.
    ///
    /// The blocks stand: nothing about them is known to be wrong, and the wallet keeps them.
    /// What the wallet cannot say is that they agree with the chain, so a consumer gating
    /// spends on sync freshness must not date its freshness from this chunk.
    ///
    /// Posture: inherited from the failure that stopped the comparison.
    #[error(
        "committed a scan chunk to height {scanned_to:?} without comparing its \
         commitment-tree roots: {source}"
    )]
    UnverifiedScanChunk {
        /// Highest block height the chunk committed.
        scanned_to: BlockHeight,
        /// Failure that stopped the comparison.
        #[source]
        source: Box<Self>,
    },

    /// A [`crate::Wallet::refresh_transparent_utxos`] walk stopped before it refreshed every
    /// transparent receiver.
    ///
    /// The receivers it refreshed keep their recorded UTXOs; the next walk visits every
    /// receiver again. `attempts` counts the attempts the walk spent, including retries that
    /// re-pinned the chain epoch and resumed at the receiver that failed.
    ///
    /// Posture: inherited from `source`, the failure that ended the walk.
    #[error(
        "transparent UTXO refresh stopped after {receivers_refreshed} of {receivers} receivers \
         and {attempts} attempts: {source}"
    )]
    TransparentUtxoRefreshIncomplete {
        /// Receivers whose UTXOs the walk recorded before it stopped.
        receivers_refreshed: u64,
        /// Receivers the walk set out to refresh. Zero when the walk failed before it listed
        /// them.
        receivers: u64,
        /// Attempts the walk spent, including the one that failed.
        attempts: u32,
        /// Failure that ended the walk.
        #[source]
        source: Box<Self>,
    },

    /// The chain source stopped following the chain, so the wallet refuses new spends: a
    /// transaction built against a frozen branch could pay from funds the chain no longer
    /// holds.
    ///
    /// Posture: [`FailurePosture::Retryable`]: retry once the sync driver reports the source
    /// recovered.
    #[error("chain source halted; new spends are refused: {cause}")]
    ChainSourceHalted {
        /// Why the source halted.
        cause: crate::SourceHalt,
    },

    /// The chain source follows shallower reorgs than the node can produce, so the wallet
    /// refuses new spends.
    ///
    /// The wallet frees an idempotency key once it judges the key's transaction unmineable at
    /// the settled tip. A reorg deeper than the source's window could still mine that
    /// transaction after its replacement was paid. Raise the source's reorg window to at
    /// least `required_blocks` (Zinder's `reorg_window_blocks`), or lower
    /// [`crate::WalletOptions::minimum_source_reorg_window_blocks`] to accept the weaker
    /// guarantee.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]: spends resume once a sync or the sync
    /// driver reads a window of at least `required_blocks`.
    #[error(
        "chain source reorg window of {reorg_window_blocks} blocks is below the required \
         {required_blocks}; new spends are refused"
    )]
    SourceReorgWindowTooShallow {
        /// Reorg window the source reported.
        reorg_window_blocks: u32,
        /// Minimum window the sync driver requires.
        required_blocks: u32,
    },

    /// The send's idempotency key names a transaction that the next block can no longer
    /// include and that the pending-broadcast verdict has not yet settled.
    ///
    /// A reorg within the chain source's window could still mine it, so paying again under
    /// another key could pay twice. Once the wallet reports
    /// [`crate::WalletEvent::PendingBroadcastUnmineable`] for `tx_id`, the same key builds a
    /// replacement; a [`crate::WalletEvent::TransactionConfirmed`] for it means it was paid.
    ///
    /// Posture: [`FailurePosture::Retryable`]: retry the same key after either event.
    #[error(
        "transaction {tx_id} bound to this idempotency key can no longer enter the next block \
         (expiry height {}) and awaits the pending-broadcast verdict",
        tx_expiry_height.as_u32()
    )]
    PendingBroadcastUnsettled {
        /// Transaction the key names.
        tx_id: TxId,
        /// The transaction's expiry height.
        tx_expiry_height: BlockHeight,
    },

    /// The node kept the submitted transaction queued for verification and never reported it
    /// accepted or already known, so nothing shows that it reached the mempool.
    ///
    /// A node answers a repeated submission of a transaction it is still verifying as queued,
    /// and drops the transaction without another answer if verification fails, for example
    /// when an input is in no block it holds. The send therefore may be lost. Its idempotency
    /// key stays bound to `tx_id`: do not pay again under another key. Retrying the same key
    /// submits the same bytes again and returns the send once the node reports it held. Once
    /// the transaction can no longer be mined, the wallet reports
    /// [`crate::WalletEvent::PendingBroadcastUnmineable`] and the key builds a replacement.
    ///
    /// Posture: [`FailurePosture::Retryable`]: retry the same key.
    #[error(
        "transaction {tx_id} stayed queued for verification at the node and was never \
         reported accepted (expiry height {})",
        tx_expiry_height.as_u32()
    )]
    BroadcastUnconfirmed {
        /// Transaction the node kept queued.
        tx_id: TxId,
        /// The transaction's expiry height.
        tx_expiry_height: BlockHeight,
    },

    /// The sync driver requires a minimum chain source reorg window and has not yet read the
    /// source's window, so the wallet refuses new spends until it has.
    ///
    /// Posture: [`FailurePosture::Retryable`]: retry once the driver has read the window,
    /// normally right after it starts. A source whose window cannot be read keeps spends
    /// refused.
    #[error(
        "chain source reorg window not yet verified against the required {required_blocks} \
         blocks; new spends are refused"
    )]
    SourceReorgWindowUnverified {
        /// Minimum window the sync driver requires.
        required_blocks: u32,
    },

    /// The sync-driver task panicked. Surfaced only by [`crate::SyncHandle::close`]; the
    /// driver task never fails while its handle is alive.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]: a panic indicates a Zally bug or an
    /// upstream invariant violation that needs investigation before a new driver is
    /// started.
    #[error("sync driver task panicked: {reason}")]
    SyncDriverFailed {
        /// Underlying join-error description.
        reason: String,
    },

    /// A viewing key could not be encoded or derived. Posture follows the inner
    /// [`ViewingKeyError`].
    #[error("viewing key error: {0}")]
    ViewingKey(#[from] ViewingKeyError),

    /// A transaction-history cursor is pinned to a block a reorg or a rebuild has since
    /// replaced, so the pages already read may no longer match the chain the wallet follows.
    ///
    /// Posture: [`FailurePosture::Restartable`]: list again from
    /// [`crate::TransactionHistoryRequest::first_page`].
    #[error(
        "transaction history cursor anchored at height {} was reorganized; list again from \
         the first page",
        anchor_height.as_u32()
    )]
    TransactionHistoryCursorStale {
        /// Height of the block the listing was pinned to.
        anchor_height: BlockHeight,
    },

    /// A transaction-history cursor was issued for another account or network.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: pass the cursor with the account whose
    /// page returned it.
    #[error("transaction history cursor belongs to another account or network")]
    TransactionHistoryCursorScopeMismatch,

    /// The bytes passed to [`crate::TransactionHistoryCursor::from_bytes`] are not a cursor
    /// this release encodes.
    ///
    /// Posture: [`FailurePosture::NotRetryable`].
    #[error("transaction history cursor bytes are malformed")]
    TransactionHistoryCursorInvalid,

    /// The account holds no received note matching the shielded receive: no note in its pool
    /// at its output index of `tx_id`, mined at its height.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: pass a receive the account's
    /// [`crate::Wallet::list_shielded_receives`] returns.
    #[error("account received no matching note in transaction {tx_id}")]
    ShieldedReceiveNotFound {
        /// Transaction the receive names.
        tx_id: TxId,
    },

    /// The chain source does not hold the receive's transaction in the block the wallet
    /// recorded for it, or the wallet's block at `mined_height` changed while the source was
    /// read. The wallet stored nothing.
    ///
    /// Posture: [`FailurePosture::Restartable`]: sync, list the receives again, and retry
    /// with the receive as now recorded.
    #[error(
        "transaction {tx_id} is not in the block the wallet holds at height {}",
        mined_height.as_u32()
    )]
    ShieldedReceiveBlockDiverged {
        /// Transaction the receive names.
        tx_id: TxId,
        /// Height the receive was recorded at.
        mined_height: BlockHeight,
    },

    /// The wallet's account holds its keys differently from how the wallet was opened, such
    /// as a seeded builder on storage whose account was imported from a UFVK.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]: open the database with the authority it
    /// was created with, or give the other authority its own database.
    #[error("the wallet's account is {stored:?}, not {requested:?}")]
    AccountKindMismatch {
        /// How the stored account holds its keys.
        stored: AccountKind,
        /// How the wallet was opened.
        requested: AccountKind,
    },

    /// The wallet tracks an imported UFVK and holds no spending key, so it cannot run
    /// `operation`, which signs or otherwise needs that key. Refused before any input is
    /// selected, locked, released, recorded, or submitted.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: the same call fails the same way. Propose a
    /// PCZT with `Wallet::propose_pczt`, complete it with the external signer that holds
    /// the key, then call `Wallet::extract_and_submit_pczt`.
    #[error("{operation} needs the spending key, which this UFVK wallet does not hold")]
    SpendingKeyUnavailable {
        /// Name of the refused `Wallet` method.
        operation: &'static str,
    },

    /// A transaction the mempool source served failed verification, so the wallet did not
    /// trial-decrypt it. The source broke its contract: it serves only transactions its node
    /// accepted, under the ID their bytes commit to.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]: check the source's network and version.
    /// A fresh observation reads the same transaction until it leaves the mempool.
    #[error("mempool transaction {tx_id} failed verification: {defect}")]
    MempoolTransactionUnverified {
        /// Transaction ID the source reported.
        tx_id: TxId,
        /// What failed.
        defect: MempoolTransactionDefect,
    },

    /// Work the wallet ran on a blocking thread panicked or was cancelled before it finished.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]: a panic indicates a Zally bug or an
    /// upstream invariant violation, and retrying repeats it.
    #[error("blocking task panicked or was cancelled: {reason}")]
    BlockingTaskFailed {
        /// Underlying join-error description.
        reason: String,
    },

    /// A payment request cannot be paid as given in one transaction.
    ///
    /// Returned by [`crate::Wallet::propose_payment_request`],
    /// [`crate::Wallet::send_payment_request`], [`crate::PaymentRequest::from_payments`], and
    /// [`crate::PaymentRequest::from_uri`] before the wallet reads its notes, unseals its seed,
    /// or records anything.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: the caller must change the request.
    #[error("payment request rejected ({kind:?}) at payment {payment_index:?}")]
    PaymentRequestRejected {
        /// Position of the offending payment in [`crate::PaymentRequest::payments`], or `None`
        /// when the request as a whole is at fault.
        payment_index: Option<usize>,
        /// What is wrong with the request.
        kind: PaymentRequestRejectionKind,
    },

    /// A shielded sweep's recipient or memo cannot be paid by one shielded transaction.
    ///
    /// Returned by [`crate::Wallet::propose_shielded_sweep`] and
    /// [`crate::Wallet::send_shielded_sweep`] before the wallet reads its notes, unseals its
    /// seed, or records anything.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]: the caller must change the sweep plan.
    #[error("shielded sweep rejected ({kind:?})")]
    ShieldedSweepRejected {
        /// What is wrong with the plan.
        kind: ShieldedSweepRejectionKind,
    },
}

impl WalletError {
    /// Operator-facing posture describing what the consumer may do.
    #[must_use]
    pub fn posture(&self) -> FailurePosture {
        match self {
            Self::Sealing(e) => bool_to_posture(e.is_retryable()),
            Self::Storage(e) => e.posture(),
            Self::KeyDerivation(e) => bool_to_posture(e.is_retryable()),
            Self::ViewingKey(e) => e.posture(),
            Self::Pczt(e) => bool_to_posture(e.is_retryable()),
            Self::PaymentDisclosureExport(e) => e.posture(),
            Self::ChainSource(e) => e.posture(),
            Self::Submitter(e) => e.posture(),
            Self::CircuitBroken { .. }
            | Self::ChainSourceHalted { .. }
            | Self::SourceReorgWindowUnverified { .. }
            | Self::PendingBroadcastUnsettled { .. }
            | Self::BroadcastUnconfirmed { .. } => FailurePosture::Retryable,
            Self::TransactionHistoryCursorStale { .. }
            | Self::ShieldedReceiveBlockDiverged { .. } => FailurePosture::Restartable,
            Self::UnverifiedScanChunk { source, .. }
            | Self::TransparentUtxoRefreshIncomplete { source, .. } => source.posture(),
            Self::ProposalRejected { kind, .. } => kind.posture(),
            Self::NetworkMismatch { .. }
            | Self::NoSealedSeed
            | Self::AccountNotFound
            | Self::AccountKindMismatch { .. }
            | Self::SubmittedTransactionIdMismatch { .. }
            | Self::TargetExpiryMismatch { .. }
            | Self::SourceReorgWindowTooShallow { .. }
            | Self::SyncDriverFailed { .. }
            | Self::MempoolTransactionUnverified { .. }
            | Self::BlockingTaskFailed { .. } => FailurePosture::RequiresOperator,
            Self::AccountAlreadyExists
            | Self::SpendingKeyUnavailable { .. }
            | Self::MemoOnTransparentRecipient
            | Self::ShieldedInputsOnTexRecipient
            | Self::InsufficientBalance { .. }
            | Self::PaymentRequestParseFailed { .. }
            | Self::PaymentRequestRejected { .. }
            | Self::ShieldedSweepRejected { .. }
            | Self::SubmissionRejected { .. }
            | Self::TransactionUnmineable { .. }
            | Self::PaymentDisclosureSourceMissing { .. }
            | Self::TargetExpiryStale { .. }
            | Self::TreeRootsDiverged { .. }
            | Self::ShieldedReceiveNotFound { .. }
            | Self::TransactionHistoryCursorScopeMismatch
            | Self::TransactionHistoryCursorInvalid => FailurePosture::NotRetryable,
        }
    }

    /// Convenience: `true` when the operation may be issued again.
    ///
    /// Equivalent to `self.posture().allows_retry()`, including the
    /// [`FailurePosture::Restartable`] case, where the caller must re-acquire its source
    /// boundary first.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        self.posture().allows_retry()
    }
}

/// Why a payment request cannot be paid as given in one transaction.
///
/// Carried by [`WalletError::PaymentRequestRejected`]. Every kind is
/// [`FailurePosture::NotRetryable`]: the same request fails the same way.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PaymentRequestRejectionKind {
    /// The request carries no payments.
    NoPayments,
    /// The payment amounts add up to more than `MAX_MONEY` (21,000,000 ZEC).
    TotalOverflow,
    /// A payment's amount is zero.
    ZeroAmount,
    /// A recipient address belongs to another network than the request's.
    RecipientNetworkMismatch,
    /// A recipient's encoded address does not decode, or decodes as another kind of address
    /// than its [`zally_core::PaymentRecipient`] variant names.
    RecipientMalformed,
    /// A payment carries a memo for a recipient that can only be paid transparently
    /// (ZIP-302), including a Unified Address whose only receiver is transparent.
    MemoOnTransparentRecipient,
    /// A recipient is a ZIP 320 TEX address. Paying one takes two transactions, and a payment
    /// request is paid by one; pay it with [`crate::Wallet::send_payment`] instead.
    TexRecipient,
}

/// Why a shielded sweep's recipient or memo cannot be paid by one shielded transaction.
///
/// Carried by [`WalletError::ShieldedSweepRejected`]. Every kind is
/// [`FailurePosture::NotRetryable`]: the same plan fails the same way.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ShieldedSweepRejectionKind {
    /// The recipient is tagged with, or encoded for, another network than the wallet's.
    RecipientNetworkMismatch,
    /// The recipient's encoded address does not decode, or decodes as another kind of
    /// address than its [`zally_core::PaymentRecipient`] variant names.
    RecipientMalformed,
    /// The plan carries a memo for a recipient that can only be paid transparently
    /// (ZIP-302), including a Unified Address whose only receiver is transparent.
    MemoOnTransparentRecipient,
    /// The recipient is a ZIP 320 TEX address, which can only be paid from a transparent
    /// input, so a sweep of shielded notes would take a second transaction.
    TexRecipient,
}

/// Maps the two-state retry posture exposed by boundary errors that still expose
/// `is_retryable: bool` (`SealingError`, `KeyDerivationError`, `PcztError`) into
/// [`FailurePosture`].
const fn bool_to_posture(is_retryable: bool) -> FailurePosture {
    if is_retryable {
        FailurePosture::Retryable
    } else {
        FailurePosture::NotRetryable
    }
}

impl From<StorageError> for WalletError {
    fn from(err: StorageError) -> Self {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "the named arms cover every variant whose translation is non-trivial; \
                      the wildcard preserves the storage error verbatim"
        )]
        match err {
            StorageError::AccountNotFound => Self::AccountNotFound,
            StorageError::AccountAlreadyExists => Self::AccountAlreadyExists,
            StorageError::AccountKindMismatch { stored, requested } => {
                Self::AccountKindMismatch { stored, requested }
            }
            StorageError::NetworkMismatch { storage, requested } => {
                Self::NetworkMismatch { storage, requested }
            }
            StorageError::InsufficientFunds {
                required_zat,
                available_zat,
            }
            | StorageError::ProposalRejected {
                kind:
                    ProposalRejectionKind::InsufficientFunds {
                        required_zat,
                        available_zat,
                    },
                ..
            } => Self::InsufficientBalance {
                requested_zat: required_zat,
                spendable_zat: available_zat,
            },
            StorageError::ProposalRejected { kind, reason } => {
                Self::ProposalRejected { kind, reason }
            }
            StorageError::TransactionHistoryNetworkMismatch => {
                Self::TransactionHistoryCursorScopeMismatch
            }
            StorageError::TransactionHistoryAnchorReorganized { anchor_height } => {
                Self::TransactionHistoryCursorStale { anchor_height }
            }
            StorageError::ShieldedReceiveNotFound { tx_id } => {
                Self::ShieldedReceiveNotFound { tx_id }
            }
            StorageError::ShieldedReceiveBlockDiverged {
                tx_id,
                mined_height,
            } => Self::ShieldedReceiveBlockDiverged {
                tx_id,
                mined_height,
            },
            other => Self::Storage(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one entry per WalletError variant keeps the posture check exhaustive"
    )]
    fn wallet_error_posture_match_complete() {
        let variants = [
            WalletError::Sealing(SealingError::NoSealedSeed),
            WalletError::Storage(StorageError::NotOpened),
            WalletError::KeyDerivation(KeyDerivationError::DerivationFailed { reason: "x".into() }),
            WalletError::ViewingKey(ViewingKeyError::NotRepresentable),
            WalletError::NoSealedSeed,
            WalletError::AccountAlreadyExists,
            WalletError::AccountNotFound,
            WalletError::NetworkMismatch {
                storage: Network::Mainnet,
                requested: Network::Testnet,
            },
            WalletError::ChainSource(ChainSourceError::Unavailable { reason: "x".into() }),
            WalletError::Submitter(SubmitterError::Unavailable { reason: "x".into() }),
            WalletError::MemoOnTransparentRecipient,
            WalletError::ShieldedInputsOnTexRecipient,
            WalletError::InsufficientBalance {
                requested_zat: Zatoshis::try_from(10_u64).unwrap_or(Zatoshis::zero()),
                spendable_zat: Zatoshis::zero(),
            },
            WalletError::PaymentRequestParseFailed { reason: "x".into() },
            WalletError::ProposalRejected {
                kind: ProposalRejectionKind::Other,
                reason: "x".into(),
            },
            WalletError::SubmissionRejected {
                reason: zally_chain::RejectionReason::Unknown,
                detail: "x".into(),
            },
            WalletError::TransactionUnmineable {
                reason: UnmineableReason::Expired {
                    expiry_height: BlockHeight::from(10),
                    next_height: BlockHeight::from(11),
                },
            },
            WalletError::SubmittedTransactionIdMismatch {
                expected: TxId::from_bytes([1; 32]),
                returned: TxId::from_bytes([2; 32]),
            },
            WalletError::Pczt(PcztError::NoMatchingKeys),
            WalletError::PaymentDisclosureExport(PaymentDisclosureExportError::ProfileUnsupported),
            WalletError::PaymentDisclosureSourceMissing {
                transaction_id: zally_core::TxId::from_bytes([0; 32]),
            },
            WalletError::CircuitBroken { operation: "test" },
            WalletError::TargetExpiryStale {
                target: BlockHeight::from(10),
                visible_tip: BlockHeight::from(20),
            },
            WalletError::TargetExpiryMismatch {
                target: BlockHeight::from(10),
                signed: BlockHeight::from(11),
            },
            WalletError::TreeRootsDiverged {
                height: BlockHeight::from(12),
            },
            WalletError::UnverifiedScanChunk {
                scanned_to: BlockHeight::from(13),
                source: Box::new(WalletError::ChainSource(
                    ChainSourceError::ChainEpochPinUnavailable,
                )),
            },
            WalletError::ChainSourceHalted {
                cause: crate::SourceHalt::VisibleTipStalled {
                    visible_tip_height: BlockHeight::from(14),
                    unchanged_since_ms: 0,
                },
            },
            WalletError::TransparentUtxoRefreshIncomplete {
                receivers_refreshed: 1,
                receivers: 2,
                attempts: 3,
                source: Box::new(WalletError::AccountNotFound),
            },
            WalletError::SyncDriverFailed { reason: "x".into() },
            WalletError::PaymentRequestRejected {
                payment_index: Some(0),
                kind: PaymentRequestRejectionKind::TexRecipient,
            },
            WalletError::ShieldedSweepRejected {
                kind: ShieldedSweepRejectionKind::TexRecipient,
            },
        ];
        for e in variants {
            let _ = e.posture();
            let _ = e.is_retryable();
        }
    }

    #[test]
    fn a_reorganized_history_cursor_restarts_from_the_first_page() {
        let stale = WalletError::from(StorageError::TransactionHistoryAnchorReorganized {
            anchor_height: BlockHeight::from(7),
        });
        assert!(matches!(
            stale,
            WalletError::TransactionHistoryCursorStale { anchor_height }
                if anchor_height == BlockHeight::from(7)
        ));
        assert_eq!(stale.posture(), FailurePosture::Restartable);
        for refused in [
            WalletError::TransactionHistoryCursorScopeMismatch,
            WalletError::TransactionHistoryCursorInvalid,
        ] {
            assert_eq!(refused.posture(), FailurePosture::NotRetryable);
        }
    }

    #[test]
    fn shielded_receive_storage_errors_keep_their_meaning_and_posture() {
        let tx_id = TxId::from_bytes([3; 32]);
        let mined_height = BlockHeight::from(15);
        let not_found = WalletError::from(StorageError::ShieldedReceiveNotFound { tx_id });
        assert!(matches!(
            not_found,
            WalletError::ShieldedReceiveNotFound { tx_id: found } if found == tx_id
        ));
        assert_eq!(not_found.posture(), FailurePosture::NotRetryable);
        let diverged = WalletError::from(StorageError::ShieldedReceiveBlockDiverged {
            tx_id,
            mined_height,
        });
        assert!(matches!(
            diverged,
            WalletError::ShieldedReceiveBlockDiverged { mined_height: height, .. }
                if height == mined_height
        ));
        assert_eq!(diverged.posture(), FailurePosture::Restartable);
        let mismatch = WalletError::from(StorageError::ShieldedReceiveTransactionMismatch {
            tx_id,
            reason: "x".into(),
        });
        assert!(matches!(
            mismatch,
            WalletError::Storage(StorageError::ShieldedReceiveTransactionMismatch { .. })
        ));
        assert_eq!(mismatch.posture(), FailurePosture::RequiresOperator);
    }

    #[test]
    fn ufvk_wallet_refusals_are_not_retryable() {
        let mismatch = WalletError::AccountKindMismatch {
            stored: AccountKind::SeedDerived,
            requested: AccountKind::UfvkImported,
        };
        assert_eq!(mismatch.posture(), FailurePosture::RequiresOperator);
        let missing_key = WalletError::SpendingKeyUnavailable {
            operation: "send_payment",
        };
        assert_eq!(missing_key.posture(), FailurePosture::NotRetryable);
        assert!(!missing_key.is_retryable());
    }

    #[test]
    fn pending_receive_failures_require_an_operator() {
        let unverified = WalletError::MempoolTransactionUnverified {
            tx_id: TxId::from_bytes([0; 32]),
            defect: MempoolTransactionDefect::Unparseable,
        };
        assert_eq!(unverified.posture(), FailurePosture::RequiresOperator);
        let blocking = WalletError::BlockingTaskFailed { reason: "x".into() };
        assert_eq!(blocking.posture(), FailurePosture::RequiresOperator);
    }

    #[test]
    fn a_rejected_payment_request_is_not_retryable() {
        let err = WalletError::PaymentRequestRejected {
            payment_index: None,
            kind: PaymentRequestRejectionKind::NoPayments,
        };
        assert_eq!(err.posture(), FailurePosture::NotRetryable);
    }

    #[test]
    fn a_refused_sweep_is_not_retryable() {
        let rejected = WalletError::ShieldedSweepRejected {
            kind: ShieldedSweepRejectionKind::RecipientMalformed,
        };
        let held = WalletError::from(StorageError::ProposalRejected {
            kind: ProposalRejectionKind::HoldsOutstanding {
                reserved_zat: Zatoshis::try_from(10_000_u64).unwrap_or(Zatoshis::zero()),
            },
            reason: "held".into(),
        });
        let changed = WalletError::from(StorageError::ProposalRejected {
            kind: ProposalRejectionKind::QuoteChanged {
                total_zat: Zatoshis::zero(),
                fee_zat: Zatoshis::zero(),
            },
            reason: "changed".into(),
        });
        for err in [rejected, held, changed] {
            assert_eq!(err.posture(), FailurePosture::NotRetryable, "{err:?}");
        }
    }

    #[test]
    fn an_unsupported_storage_operation_requires_operator() {
        let err = WalletError::from(StorageError::OperationUnsupported {
            operation: "prepare_payments",
        });
        assert_eq!(err.posture(), FailurePosture::RequiresOperator);
    }

    #[test]
    fn a_halted_source_refuses_spends_until_it_recovers() {
        let err = WalletError::ChainSourceHalted {
            cause: crate::SourceHalt::VisibleTipStalled {
                visible_tip_height: BlockHeight::from(14),
                unchanged_since_ms: 0,
            },
        };
        assert_eq!(err.posture(), FailurePosture::Retryable);
    }

    #[test]
    fn network_mismatch_requires_operator() {
        let err = WalletError::NetworkMismatch {
            storage: Network::Mainnet,
            requested: Network::Testnet,
        };
        assert_eq!(err.posture(), FailurePosture::RequiresOperator);
        assert!(!err.is_retryable());
    }

    fn storage_rejection(kind: ProposalRejectionKind) -> WalletError {
        WalletError::from(StorageError::ProposalRejected {
            kind,
            reason: "upstream detail".to_owned(),
        })
    }

    #[test]
    fn storage_proposal_rejections_keep_their_kind_and_posture() {
        let expected = [
            (
                ProposalRejectionKind::InputsLocked,
                FailurePosture::Retryable,
            ),
            (
                ProposalRejectionKind::TransactionTooLarge,
                FailurePosture::NotRetryable,
            ),
            (
                ProposalRejectionKind::ExpiryConflictsWithCanonicalCrossing {
                    requested_expiry_height: BlockHeight::from(4_500_000),
                },
                FailurePosture::NotRetryable,
            ),
            (
                ProposalRejectionKind::RecipientAddressExpired,
                FailurePosture::NotRetryable,
            ),
            (
                ProposalRejectionKind::OrchardRecipientNeedsIronwood,
                FailurePosture::NotRetryable,
            ),
            (
                ProposalRejectionKind::SelectionContractViolated,
                FailurePosture::RequiresOperator,
            ),
            (ProposalRejectionKind::Other, FailurePosture::NotRetryable),
        ];
        for (kind, posture) in expected {
            let err = storage_rejection(kind);
            assert!(
                matches!(&err, WalletError::ProposalRejected { kind: actual, reason }
                    if *actual == kind && reason == "upstream detail"),
                "{err:?}"
            );
            assert_eq!(err.posture(), posture, "{kind:?}");
        }
    }

    #[test]
    fn insufficient_funds_rejection_reports_insufficient_balance() {
        let required_zat = Zatoshis::try_from(20_000_u64).unwrap_or(Zatoshis::zero());
        let available_zat = Zatoshis::try_from(10_000_u64).unwrap_or(Zatoshis::zero());
        let err = storage_rejection(ProposalRejectionKind::InsufficientFunds {
            required_zat,
            available_zat,
        });
        assert!(
            matches!(err, WalletError::InsufficientBalance { requested_zat, spendable_zat }
                if requested_zat == required_zat && spendable_zat == available_zat),
            "{err:?}"
        );
        assert_eq!(err.posture(), FailurePosture::NotRetryable);
    }

    #[test]
    fn unfinished_proposal_artifact_stays_a_storage_error() {
        let err = WalletError::from(StorageError::ProposalBuildFailed {
            reason: "pczt serialize failed".to_owned(),
            posture: FailurePosture::NotRetryable,
        });
        assert!(matches!(
            err,
            WalletError::Storage(StorageError::ProposalBuildFailed { .. })
        ));
        assert_eq!(err.posture(), FailurePosture::NotRetryable);
    }

    #[test]
    fn provisioning_dead_ends_require_operator() {
        for err in [WalletError::NoSealedSeed, WalletError::AccountNotFound] {
            assert_eq!(err.posture(), FailurePosture::RequiresOperator);
            assert!(!err.is_retryable());
        }
    }

    #[test]
    fn chain_source_posture_delegates_to_inner() {
        let err = WalletError::ChainSource(ChainSourceError::MalformedCompactBlock {
            block_height: zally_core::BlockHeight::from(1),
            reason: "x".into(),
        });
        assert_eq!(err.posture(), FailurePosture::RequiresOperator);
    }

    #[test]
    fn sync_driver_failed_requires_operator() {
        let err = WalletError::SyncDriverFailed {
            reason: "panicked".into(),
        };
        assert_eq!(err.posture(), FailurePosture::RequiresOperator);
        assert!(!err.is_retryable());
    }

    #[test]
    fn unverified_scan_chunk_inherits_its_source_posture() {
        let err = WalletError::UnverifiedScanChunk {
            scanned_to: BlockHeight::from(9),
            source: Box::new(WalletError::ChainSource(
                ChainSourceError::ChainEpochPinUnavailable,
            )),
        };
        assert_eq!(err.posture(), FailurePosture::Restartable);
        assert!(err.is_retryable());
    }

    #[test]
    fn incomplete_transparent_utxo_refresh_inherits_its_source_posture() {
        let err = WalletError::TransparentUtxoRefreshIncomplete {
            receivers_refreshed: 4,
            receivers: 31,
            attempts: 8,
            source: Box::new(WalletError::ChainSource(
                ChainSourceError::ChainEpochPinUnavailable,
            )),
        };
        assert_eq!(err.posture(), FailurePosture::Restartable);
        assert!(err.is_retryable());
    }

    #[test]
    fn tree_roots_diverged_is_not_retryable() {
        let err = WalletError::TreeRootsDiverged {
            height: BlockHeight::from(7),
        };
        assert_eq!(err.posture(), FailurePosture::NotRetryable);
        assert!(!err.is_retryable());
    }
}
