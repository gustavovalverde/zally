//! `WalletStorage` trait.

use async_trait::async_trait;
use zally_core::{
    AccountId, BlockHash, BlockHeight, CompactBlockArtifact, HoldId, IdempotencyKey, MemoBytes,
    Network, OutPoint, TreeStateArtifact, TxId, Zatoshis,
};

use crate::ReceivedShieldedNoteId;

/// The storage backend behind a wallet handle.
///
/// Returned by [`WalletStorage::kind`] so the wallet capability descriptor can advertise the
/// in-use backend without `std::any::type_name::<St>()` introspection.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum StorageKind {
    /// `zally_storage::Sqlite`.
    Sqlite,
    /// A custom storage backend provided by the operator.
    Custom,
}

/// One atomically recorded visible/settled chain-tip pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChainTips {
    /// Highest source-visible block.
    pub visible: BlockHeight,
    /// Source-settled reorg-window watermark used by finality policy.
    pub settled: BlockHeight,
}
use zally_keys::{SeedMaterial, Ufvk};
use zcash_address::ZcashAddress;
use zcash_client_backend::data_api::scanning::ScanRange;
use zcash_client_backend::zip321::TransactionRequest;
use zcash_keys::address::UnifiedAddress;
use zcash_proofs::prover::LocalTxProver;
use zcash_protocol::ShieldedPool;
use zip32::DiversifierIndex;

use crate::account_balance_row::AccountBalanceRow;
use crate::error::StorageError;
use crate::exposed_address_row::ExposedAddressRow;
use crate::hold_row::{HeldNote, HoldRow};
use crate::pending_broadcast_input_row::PendingBroadcastInputRow;
use crate::reverted_broadcast_row::RevertedBroadcastRow;

/// Request body for [`WalletStorage::scan_blocks`].
///
/// Wraps `zcash_client_backend::data_api::chain::scan_cached_blocks`. The storage
/// implementation owns access to the internal `WalletDb`; the caller supplies the compact
/// blocks (typically drained from a `ChainSource`), the height the first block is at, and
/// the `ChainState` valid for the block just before `from_height`.
pub struct ScanRequest {
    /// Compact blocks to scan, in ascending height order.
    pub blocks: Vec<CompactBlockArtifact>,
    /// Height of the first block in `blocks`. Must equal `from_state.block_height() + 1`.
    pub from_height: BlockHeight,
    /// Commitment tree state valid for the block at `from_height - 1`.
    pub from_state: TreeStateArtifact,
}

impl ScanRequest {
    /// Constructs a scan request.
    #[must_use]
    pub fn new(
        blocks: Vec<CompactBlockArtifact>,
        from_height: BlockHeight,
        from_state: TreeStateArtifact,
    ) -> Self {
        Self {
            blocks,
            from_height,
            from_state,
        }
    }
}

/// Outcome of a successful [`WalletStorage::scan_blocks`] call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ScanResult {
    /// Height the scanner advanced to (inclusive).
    pub scanned_to_height: BlockHeight,
    /// Number of blocks actually scanned.
    pub block_count: u64,
}

/// Wallet note-commitment tree roots at one scanned block.
///
/// Compare these against the chain's tree-state roots at the same height to detect
/// commitment-tree corruption, which surfaces downstream as shielded proofs the network
/// rejects.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct CommitmentTreeRoots {
    /// Sapling note-commitment tree root, little-endian, or `None` if the wallet has none to report.
    pub sapling: Option<[u8; 32]>,
    /// Orchard note-commitment tree root, little-endian, or `None` if the wallet has none to report.
    pub orchard: Option<[u8; 32]>,
    /// Ironwood note-commitment tree root, little-endian, or `None` if the wallet has none to report.
    pub ironwood: Option<[u8; 32]>,
}

/// Request body for [`WalletStorage::propose_payment`].
///
/// Wraps `zcash_client_backend::data_api::wallet::propose_standard_transfer_to_address` so
/// the wallet layer can build a Zally proposal without depending on the upstream proposal
/// generics. Carries the single-output ZIP-317 conventional fee path; richer multi-output
/// and custom-fee plans land alongside their own request constructors.
///
/// The storage backend transparently excludes wallet-owned outpoints that are locked by a
/// still-unconfirmed broadcast at its `InputSource::get_spendable_transparent_outputs`
/// override; callers do not pass an exclusion set.
pub struct ProposalPaymentRequest {
    /// Spending account.
    pub account_id: AccountId,
    /// Recipient address, already validated by the wallet layer (encoded string form).
    pub recipient_encoded: String,
    /// Amount to send.
    pub amount_zat: Zatoshis,
    /// Optional memo (the wallet layer enforces the no-memo-on-transparent rule before this).
    pub memo: Option<Vec<u8>>,
    /// Shielded pool from which inputs may be selected.
    ///
    /// `None` permits the upstream default multi-pool policy.
    pub source_pool: Option<ShieldedPool>,
}

impl ProposalPaymentRequest {
    /// Constructs a payment request.
    #[must_use]
    pub const fn new(
        account_id: AccountId,
        recipient_encoded: String,
        amount_zat: Zatoshis,
        memo: Option<Vec<u8>>,
    ) -> Self {
        Self {
            account_id,
            recipient_encoded,
            amount_zat,
            memo,
            source_pool: None,
        }
    }

    /// Restricts shielded input selection to `source_pool`.
    #[must_use]
    pub const fn with_source_pool(mut self, source_pool: ShieldedPool) -> Self {
        self.source_pool = Some(source_pool);
        self
    }
}

/// Request body for [`WalletStorage::propose_shielded_sweep`] and
/// [`WalletStorage::prepare_shielded_sweep`]: every spendable note of one shielded pool, paid
/// to one recipient.
#[non_exhaustive]
pub struct ShieldedSweepRequest {
    /// Network on which the recipient was checked.
    pub network: Network,
    /// Spending account.
    pub account_id: AccountId,
    /// The only pool whose notes are spent.
    pub source_pool: ShieldedPool,
    /// Recipient, already checked by the wallet layer for network, kind, and that it is not
    /// a ZIP 320 TEX address.
    pub recipient: ZcashAddress,
    /// Memo for the recipient, already checked by the wallet layer against the recipient.
    pub memo: Option<MemoBytes>,
}

impl ShieldedSweepRequest {
    /// Constructs a sweep request.
    #[must_use]
    pub const fn new(
        network: Network,
        account_id: AccountId,
        source_pool: ShieldedPool,
        recipient: ZcashAddress,
        memo: Option<MemoBytes>,
    ) -> Self {
        Self {
            network,
            account_id,
            source_pool,
            recipient,
            memo,
        }
    }
}

/// Request body for [`WalletStorage::shield_transparent_funds`].
///
/// Shields wallet-owned transparent UTXOs into the account's internal shielded receiver.
/// The storage backend transparently excludes outpoints locked by a still-unconfirmed
/// wallet-owned broadcast at the `InputSource::get_spendable_transparent_outputs` override.
pub struct ShieldTransparentRequest {
    /// Account that owns the transparent UTXOs and receives the shielded output.
    pub account_id: AccountId,
    /// Minimum total transparent input value to shield.
    pub shielding_threshold_zat: Zatoshis,
    /// Shielded pool that receives the swept funds.
    ///
    /// `None` preserves the storage backend's activation-aware default.
    pub destination_pool: Option<ShieldedPool>,
    /// The chain source's latest visible tip, when the caller has read one.
    ///
    /// Transparent maturity is judged at the lower of this and the wallet's chain tip. A
    /// source that regressed below the tip the wallet recorded, for example a node restarted
    /// onto a shorter branch, mines the shielding transaction above its own tip, so an
    /// output counted mature only against the wallet's higher tip would be rejected there.
    /// `None` judges maturity at the wallet's chain tip alone.
    pub source_tip_height: Option<BlockHeight>,
}

impl ShieldTransparentRequest {
    /// Constructs a transparent shielding request.
    #[must_use]
    pub const fn new(account_id: AccountId, shielding_threshold_zat: Zatoshis) -> Self {
        Self {
            account_id,
            shielding_threshold_zat,
            destination_pool: None,
            source_tip_height: None,
        }
    }

    /// Returns the request with an explicit shielded destination pool.
    #[must_use]
    pub const fn with_destination_pool(mut self, destination_pool: ShieldedPool) -> Self {
        self.destination_pool = Some(destination_pool);
        self
    }

    /// Returns the explicit shielded destination pool, if one was selected.
    #[must_use]
    pub const fn destination_pool(&self) -> Option<ShieldedPool> {
        self.destination_pool
    }

    /// Returns the request with the chain source's latest visible tip, so transparent
    /// maturity is judged at the lower of it and the wallet's chain tip.
    #[must_use]
    pub const fn with_source_tip_height(mut self, source_tip_height: BlockHeight) -> Self {
        self.source_tip_height = Some(source_tip_height);
        self
    }
}

/// One prepared transaction returned by [`WalletStorage::prepare_payment`] or
/// [`WalletStorage::shield_transparent_funds`].
///
/// The transaction has been signed, persisted to the wallet DB, and is ready to broadcast.
/// `transparent_inputs` carries the outpoints the proposal selected so callers can record a
/// pending-broadcast row without re-parsing the raw transaction.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PreparedTransaction {
    /// Transaction identifier.
    pub tx_id: TxId,
    /// Raw wire bytes ready for `Submitter::submit`.
    pub raw_bytes: Vec<u8>,
    /// Transparent outpoints consumed by this transaction, with their values.
    pub transparent_inputs: Vec<(OutPoint, Zatoshis)>,
    /// Block height at which Zcash consensus will reject this transaction if it has
    /// not been mined. Callers use this to bound the time they wait for confirmation
    /// before classifying the broadcast as expired.
    pub tx_expiry_height: BlockHeight,
    /// Fee the transaction pays, as the backend stored it with the transaction, or `None`
    /// when the backend does not report it. Set with [`Self::with_fee_zat`].
    pub fee_zat: Option<Zatoshis>,
}

impl PreparedTransaction {
    /// Constructs a prepared transaction record that reports no fee.
    #[must_use]
    pub const fn new(
        tx_id: TxId,
        raw_bytes: Vec<u8>,
        transparent_inputs: Vec<(OutPoint, Zatoshis)>,
        tx_expiry_height: BlockHeight,
    ) -> Self {
        Self {
            tx_id,
            raw_bytes,
            transparent_inputs,
            tx_expiry_height,
            fee_zat: None,
        }
    }

    /// Returns the record with the fee the transaction pays.
    #[must_use]
    pub const fn with_fee_zat(mut self, fee_zat: Zatoshis) -> Self {
        self.fee_zat = Some(fee_zat);
        self
    }
}

/// One unspent shielded note row returned by [`WalletStorage::list_unspent_shielded_notes`].
///
/// Carries the upstream `zcash_protocol::ShieldedPool` directly so storage stays free of
/// chain-vocabulary deps. The wallet layer maps `protocol` onto its own `ShieldedPool`
/// vocabulary before returning to operators.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct UnspentShieldedNoteRow {
    /// Pool this note lives on.
    pub protocol: zcash_protocol::ShieldedPool,
    /// Unspent value in this note.
    pub value_zat: Zatoshis,
    /// Transaction that created the note.
    pub tx_id: TxId,
    /// Output index within the producing transaction (Sapling output index or Orchard
    /// action index, depending on `protocol`).
    pub output_index: u32,
    /// Height at which the note's producing transaction was mined.
    pub mined_height: BlockHeight,
}

/// One shielded note received by an account, in the form returned by
/// [`WalletStorage::received_shielded_notes_mined_in_range`] and
/// [`WalletStorage::list_shielded_receives_for_account`].
///
/// Distinguishes itself from [`UnspentShieldedNoteRow`] by including notes that may have
/// been spent after they were received: the row reports the receive event, not the current
/// spendability state. Used by the wallet event stream to emit one
/// `ShieldedReceiveObserved` per note seen in the scanned block range, and by the inflow
/// classifier to attribute receives to one of three provenance categories.
///
/// `is_change` and `spent_our_inputs` together let a consumer label whether the wallet
/// itself produced this receive. A self-funded change output sets both true; a transparent
/// or shielded sweep of the wallet's own funds sets `spent_our_inputs` true without
/// `is_change`; a third-party transfer leaves both false.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ReceivedShieldedNoteRow {
    /// Account that owns the note.
    pub account_id: AccountId,
    /// Pool this note lives on.
    pub protocol: zcash_protocol::ShieldedPool,
    /// Note value at the time of receipt.
    pub value_zat: Zatoshis,
    /// Transaction that created the note.
    pub tx_id: TxId,
    /// Output index within the producing transaction.
    pub output_index: u32,
    /// Height at which the note's producing transaction was mined.
    pub mined_height: BlockHeight,
    /// Block header timestamp in milliseconds (Unix epoch), sourced from the
    /// `blocks.time` column at the row's `mined_height`. The authoritative receive
    /// time across both the live event path and historical replay.
    pub block_timestamp_ms: u64,
    /// True when `zcash_client_sqlite` marked this note as change for the receiving
    /// account, meaning the receiving account also spent notes in the producing
    /// transaction and the note is internally-scoped.
    ///
    /// The flag only moves from false to true. `zcash_client_sqlite` sets it late when the
    /// scanner could not see the funding spend, including through wallet migrations such
    /// as `fix_bad_ironwood_change_flagging`, so a later read can report `true` for a note
    /// an earlier read or event reported as `false`. The latest read is authoritative.
    pub is_change: bool,
    /// True when the producing transaction's input set includes any UTXO or shielded
    /// note owned by the receiving account, across the Sapling, Orchard, Ironwood,
    /// and transparent pools. False for third-party transfers.
    pub spent_our_inputs: bool,
    /// Diversifier index of the account's external address the note was sent to, as
    /// recorded by the wallet database when it decrypted the note.
    ///
    /// `None` when the database recorded no external receiving address: internal-scope
    /// (change and shielding) notes, and notes stored without that link. The index equals
    /// [`ExposedAddressRow::diversifier_index`] of the paid address.
    pub diversifier_index: Option<DiversifierIndex>,
}

/// One transparent receiver the wallet should refresh through a chain source.
///
/// Compact blocks do not carry enough transparent-output detail for wallet discovery.
/// The wallet sync loop asks storage for the exposed transparent receivers and then asks
/// `ChainSource` for matching UTXOs.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TransparentReceiverRow {
    /// Account that owns this receiver.
    pub account_id: AccountId,
    /// Receiver `scriptPubKey` bytes.
    pub script_pub_key_bytes: Vec<u8>,
}

impl TransparentReceiverRow {
    /// Constructs a transparent receiver row.
    #[must_use]
    pub fn new(account_id: AccountId, script_pub_key_bytes: Vec<u8>) -> Self {
        Self {
            account_id,
            script_pub_key_bytes,
        }
    }
}

/// One transparent UTXO discovered by a chain source and ready to record in storage.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TransparentUtxoRow {
    /// Transaction that produced this output.
    pub tx_id: TxId,
    /// Output index within the producing transaction.
    pub output_index: u32,
    /// UTXO value.
    pub value_zat: Zatoshis,
    /// Height at which this output was mined.
    pub mined_height: BlockHeight,
    /// Output `scriptPubKey` bytes.
    pub script_pub_key_bytes: Vec<u8>,
}

impl TransparentUtxoRow {
    /// Constructs a transparent UTXO row.
    #[must_use]
    pub fn new(
        tx_id: TxId,
        output_index: u32,
        value_zat: Zatoshis,
        mined_height: BlockHeight,
        script_pub_key_bytes: Vec<u8>,
    ) -> Self {
        Self {
            tx_id,
            output_index,
            value_zat,
            mined_height,
            script_pub_key_bytes,
        }
    }
}

/// The complete unspent set a chain source reported for one transparent receiver at one
/// chain epoch.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TransparentUnspentSet {
    /// Network of the chain source that served the set.
    pub network: Network,
    /// Receiver `scriptPubKey` bytes the set was read for.
    pub script_pub_key_bytes: Vec<u8>,
    /// Visible tip of the chain epoch that served the set. The set says nothing about an
    /// output mined above this height.
    pub observed_at_height: BlockHeight,
    /// Every unspent output the chain source reported for the receiver.
    pub utxos: Vec<TransparentUtxoRow>,
}

impl TransparentUnspentSet {
    /// Constructs a transparent unspent set.
    #[must_use]
    pub fn new(
        network: Network,
        script_pub_key_bytes: Vec<u8>,
        observed_at_height: BlockHeight,
        utxos: Vec<TransparentUtxoRow>,
    ) -> Self {
        Self {
            network,
            script_pub_key_bytes,
            observed_at_height,
            utxos,
        }
    }
}

/// Summary of one [`WalletStorage::record_transparent_unspent_set`] call.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TransparentUnspentSetRecorded {
    /// Network of the storage that recorded the set.
    pub network: Network,
    /// Number of reported outputs recorded.
    pub recorded_count: u64,
    /// Recorded outputs of the receiver that the set no longer contains, now out of every
    /// balance and proposal.
    pub retired_outpoints: Vec<OutPoint>,
}

/// Summary of a successful [`WalletStorage::propose_payment`] or
/// [`WalletStorage::propose_payments`] call.
///
/// Covers every transaction the proposal builds. A ZIP 320 TEX payment builds two: its total,
/// count, and fee include both, and the ephemeral output that funds the second is no payment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ProposalSummary {
    /// Sum of the recipient payments.
    pub total_zat: Zatoshis,
    /// Fee of every transaction the proposal builds, together.
    pub fee_zat: Zatoshis,
    /// Min chain height required to execute the proposal.
    pub min_target_height: BlockHeight,
    /// Number of recipient payments.
    pub output_count: usize,
    /// `nExpiryHeight` of the paying transaction when it is built at `min_target_height`.
    pub expiry_height: BlockHeight,
}

/// Request body for [`WalletStorage::create_hold`].
///
/// Carries everything the storage layer needs to persist a fresh dispense reservation
/// row and enforce the "amount sum stays within spendable" invariant atomically with
/// any concurrent reservation attempt.
#[derive(Clone, Debug)]
pub struct HoldRecord {
    /// Wallet-issued identifier for the new reservation.
    pub hold_id: HoldId,
    /// Caller-supplied request identifier (idempotency anchor) for the reservation.
    pub request_id: IdempotencyKey,
    /// Caller-supplied idempotency key for the eventual broadcast.
    pub idempotency_key: IdempotencyKey,
    /// Account the reservation belongs to.
    pub account_id: AccountId,
    /// Amount the caller wants to reserve.
    pub amount_zat: Zatoshis,
    /// Spendable amount the wallet observed at reservation time, used by the storage
    /// layer to enforce the amount-sum invariant. Callers compute this as
    /// `total_spendable - sum_active_reservations`; the storage layer rechecks the same
    /// invariant inside its sqlite transaction so two concurrent reservations cannot
    /// both pass an overlapping pre-check.
    /// [`WalletStorage::create_hold_within_spendable_notes`] also bounds it by the notes
    /// still spendable when the row is inserted.
    pub spendable_for_check_zat: Zatoshis,
    /// Notes the wallet considered locked at reservation time. Informational only;
    /// the enforcement contract is amount-based.
    pub locked_notes: Vec<HeldNote>,
    /// Unix milliseconds when the reservation was recorded.
    pub reserved_at_ms: u64,
}

/// Request body for [`WalletStorage::record_pending_broadcast_inputs`].
///
/// Carries the metadata a wallet-owned broadcast needs to register itself with the
/// operator read model: the broadcast txid, the account it belongs to, when the
/// broadcast happened (wall-clock and chain tip), and the transparent outpoints the
/// transaction consumes (each paired with its value).
#[derive(Clone, Debug)]
pub struct PendingBroadcastRecord {
    /// Identifier of the wallet-owned transaction that consumed the outpoints.
    pub broadcast_tx_id: TxId,
    /// Account that owns the broadcast.
    pub account_id: AccountId,
    /// Unix milliseconds when the wallet recorded the broadcast.
    pub broadcast_at_ms: u64,
    /// Chain tip the wallet had observed at broadcast time. `None` when no tip was recorded.
    pub broadcast_at_height: Option<BlockHeight>,
    /// Each transparent input the broadcast consumes, paired with its value.
    pub inputs: Vec<(OutPoint, zally_core::Zatoshis)>,
}

/// A wallet-owned broadcast whose fate the wallet has not settled.
///
/// Returned by [`WalletStorage::list_pending_broadcast_transactions`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingBroadcastTransaction {
    /// Identifier of the broadcast transaction.
    pub broadcast_tx_id: TxId,
    /// Serialized transaction as the wallet stored it.
    pub raw_bytes: Vec<u8>,
    /// Height the wallet observed the transaction mined at, or `None` while it is unmined.
    pub mined_height: Option<BlockHeight>,
}

/// A dispense hold finalized with a transaction [`WalletStorage::record_unmineable_transaction`]
/// recorded as unmineable.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct UnmineableHold {
    /// The settled hold.
    pub hold_id: HoldId,
    /// Request identifier the hold was reserved under.
    pub request_id: IdempotencyKey,
    /// True when the hold is active again; false when it was released because another
    /// active hold holds `request_id`.
    pub is_reopened: bool,
}

/// Wallet activity a [`WalletStorage::revert_blocks_above`] call un-mined.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct RevertedBlocks {
    /// Shielded notes received in a reverted block, each with the height it was mined at.
    pub receives: Vec<ReceivedShieldedNoteRow>,
    /// Wallet transactions mined in a reverted block, with the height each was mined at.
    pub transactions: Vec<(TxId, BlockHeight)>,
}

/// Account setup at a verified birthday, for storage that can hold a wallet to a checked
/// first scan.
///
/// A verified birthday is anchored at a `prior` tree state the caller verified against the
/// network; the birthday is the block after `prior`. Creating or resetting the account this
/// way records the birthday as pending in the same storage transaction as the account. The
/// record is durable, so it survives a restart, and until the birthday's first scan passes
/// its checks the storage refuses every scan or reset that would skip them:
/// [`WalletStorage::scan_blocks`], [`WalletStorage::scan_blocks_to_tip`],
/// [`WalletStorage::recreate_with_account`], [`WalletStorage::revert_blocks_above`],
/// and a [`WalletStorage::scan_blocks_to_state`]
/// that does not start at the birthday all return [`StorageError::VerifiedBirthdayPending`].
///
/// The first [`WalletStorage::scan_blocks_to_state`] that starts at the birthday, from
/// `prior`'s block, and ends at a verified tree state completes the birthday in its own
/// transaction. A failed check leaves the birthday pending and the wallet unchanged.
///
/// Reach it through [`WalletStorage::checked_birthdays`].
#[async_trait]
pub trait CheckedBirthdayStorage: Send + Sync {
    /// Creates the wallet's first account for `seed`, as
    /// [`WalletStorage::create_account_for_seed`] does, anchored at the verified `prior`
    /// state, and records the block after `prior` as the pending verified birthday.
    ///
    /// The account and the pending birthday commit together or not at all.
    ///
    /// `not_retryable` on `AccountAlreadyExists` or a `prior` state for another network.
    /// `retryable` on transient I/O.
    async fn create_account_for_verified_birthday(
        &self,
        seed: &SeedMaterial,
        prior: TreeStateArtifact,
    ) -> Result<AccountId, StorageError>;

    /// Rebuilds the wallet database, as [`WalletStorage::recreate_with_account`] does,
    /// anchored at the verified `prior` state, and records the block after `prior` as the
    /// pending verified birthday.
    ///
    /// The rebuilt database holds the pending birthday before it replaces the live one, so
    /// no crash leaves a reset wallet without it. A birthday pending in the discarded
    /// database is replaced, never carried over.
    ///
    /// `not_retryable` on a `prior` state for another network. `requires_operator` on
    /// migration failure. `retryable` on transient I/O.
    async fn recreate_with_verified_birthday(
        &self,
        seed: &SeedMaterial,
        prior: TreeStateArtifact,
    ) -> Result<AccountId, StorageError>;

    /// Returns the pending verified birthday's height, or `None` when no verified birthday
    /// awaits its checked first scan.
    ///
    /// `retryable` on transient I/O.
    async fn pending_verified_birthday(&self) -> Result<Option<BlockHeight>, StorageError>;

    /// Scans a verified range starting at the pending birthday. Applies the same checks as
    /// [`WalletStorage::scan_blocks_to_state`] and clears the pending marker in the scan
    /// transaction. Only the caller that completes the birthday receives `Some`.
    ///
    /// If another caller has completed setup, returns `None` without scanning. The check
    /// for pending work must share the scan transaction, even if the caller checked earlier.
    async fn scan_pending_birthday(
        &self,
        request: ScanRequest,
        expected: TreeStateArtifact,
    ) -> Result<Option<ScanResult>, StorageError>;
}

/// Trait abstracting the wallet database.
///
/// Every implementation returns [`StorageError`]; backends with a native error type translate
/// inside their impl.
#[async_trait]
pub trait WalletStorage: Send + Sync + 'static {
    /// Opens or creates the wallet database. Runs schema migrations before returning.
    /// Idempotent.
    ///
    /// `retryable` on transient I/O. `requires_operator` on schema migration failure.
    async fn open_or_create(&self) -> Result<(), StorageError>;

    /// Creates the wallet's first account for `seed`, anchored at `prior_chain_state`.
    ///
    /// `prior_chain_state` is the note commitment tree state at the block immediately before
    /// the operator-chosen birthday height. It carries the real Sapling, Orchard, and Ironwood
    /// frontiers fetched from the chain source; passing empty frontiers at a non-genesis birthday
    /// makes the first call to [`WalletStorage::scan_blocks`] fail closed with
    /// `NonSequentialBlocks` because the wallet's commitment tree progression no longer
    /// matches the chain.
    ///
    /// Zally holds one account per wallet: a database that already holds an account, from a
    /// seed or a UFVK, returns [`StorageError::AccountAlreadyExists`].
    ///
    /// `not_retryable` on `AccountAlreadyExists`. `retryable` on transient I/O.
    /// `requires_operator` on migration mismatch.
    async fn create_account_for_seed(
        &self,
        seed: &SeedMaterial,
        prior_chain_state: TreeStateArtifact,
    ) -> Result<AccountId, StorageError>;

    /// Rebuilds the wallet database with a fresh account for `seed`, anchored at
    /// `prior_chain_state`, and keeps the payment ledger.
    ///
    /// The deepest rung of the sync driver's repair ladder: wallet chain state is
    /// disposable derived state, so when it can no longer be reconciled with the chain
    /// (for example a note commitment tree conflict that a bounded rewind cannot clear)
    /// the repair is to rebuild from the birthday.
    ///
    /// Every piece of derived chain state starts fresh: scanned blocks, notes, commitment
    /// trees, the scan queue, recorded chain tips, and the transactions the wallet knew.
    /// The payment ledger survives: send idempotency records, holds, finalized PCZTs,
    /// pending PCZT and broadcast inputs, reverted broadcasts awaiting reconciliation, and
    /// the chain-event cursor. The replacement is built beside the live database and
    /// swapped in only once complete, so a failure leaves the prior wallet in place.
    ///
    /// The returned [`AccountId`] equals the one the discarded database held for the same
    /// seed: account identity is key identity, not database identity.
    ///
    /// `requires_operator` on migration failure. `retryable` on transient I/O.
    /// `requires_operator` with [`StorageError::VerifiedBirthdayPending`], leaving the wallet
    /// as it was, when the live database holds a pending verified birthday this reset would
    /// erase; reset with [`CheckedBirthdayStorage::recreate_with_verified_birthday`] instead.
    async fn recreate_with_account(
        &self,
        seed: &SeedMaterial,
        prior_chain_state: TreeStateArtifact,
    ) -> Result<AccountId, StorageError>;

    /// Looks up the [`AccountId`] for the account whose UFVK matches the seed.
    ///
    /// Returns `Ok(None)` if no account matches. A backend that supports
    /// [`Self::create_account_for_ufvk`] returns [`StorageError::AccountKindMismatch`] when the
    /// matching account was imported from a UFVK, because the seed must not sign for an
    /// account the wallet tracks without it.
    ///
    /// `not_retryable` on no match; `requires_operator` on an account kind mismatch.
    async fn find_account_for_seed(
        &self,
        seed: &SeedMaterial,
    ) -> Result<Option<AccountId>, StorageError>;

    /// Creates the wallet's first account by importing `ufvk`, anchored at
    /// `prior_chain_state`, and returns its [`AccountId`].
    ///
    /// The account tracks received notes, their spends, and the witnesses a PCZT proposal
    /// needs, but no spending key: an external signer holds it. The [`AccountId`] is the one a
    /// seed-derived account with the same UFVK has, so a seed-free wallet and its seeded
    /// counterpart name the account identically. `prior_chain_state` follows the rules of
    /// [`Self::create_account_for_seed`].
    ///
    /// Every check runs before the database changes. A key for another network fails with
    /// [`StorageError::NetworkMismatch`], and a key with no ZIP-316 Revision 0 encoding, from
    /// which the identity derives, fails with [`StorageError::KeyDerivationFailed`]. A database
    /// that already holds an account fails with [`StorageError::AccountAlreadyExists`], so a
    /// different account is never replaced or extended.
    ///
    /// The default returns [`StorageError::OperationUnsupported`].
    ///
    /// `not_retryable` on an existing account or an unrepresentable key. `requires_operator`
    /// on a network mismatch or a backend that does not implement it. `retryable` on
    /// transient I/O.
    async fn create_account_for_ufvk(
        &self,
        ufvk: &Ufvk,
        prior_chain_state: TreeStateArtifact,
    ) -> Result<AccountId, StorageError> {
        let _ = (ufvk, prior_chain_state);
        Err(StorageError::OperationUnsupported {
            operation: "create_account_for_ufvk",
        })
    }

    /// Looks up the [`AccountId`] of the account imported from exactly `ufvk`.
    ///
    /// Returns `Ok(None)` when the database holds no account with this identity, including
    /// one that shares only some of the key's components. A seed-derived account with this
    /// identity fails with [`StorageError::AccountKindMismatch`], because a seed-free wallet
    /// must not open an account whose spends the seed signs. A key for another network fails
    /// with [`StorageError::NetworkMismatch`].
    ///
    /// The default returns [`StorageError::OperationUnsupported`].
    ///
    /// `requires_operator` on a mismatch or a backend that does not implement it.
    /// `retryable` on transient I/O.
    async fn find_account_for_ufvk(&self, ufvk: &Ufvk) -> Result<Option<AccountId>, StorageError> {
        let _ = ufvk;
        Err(StorageError::OperationUnsupported {
            operation: "find_account_for_ufvk",
        })
    }

    /// Rebuilds the wallet database with a fresh account imported from `ufvk`, anchored at
    /// `prior_chain_state`, and keeps the payment ledger.
    ///
    /// The UFVK counterpart of [`Self::recreate_with_account`], with the same derived-state
    /// reset, ledger guarantees, and stable [`AccountId`]. It checks the key's network and
    /// identity as [`Self::create_account_for_ufvk`] does before it discards anything. An
    /// open database whose account is another identity fails with
    /// [`StorageError::AccountAlreadyExists`], and one whose account was derived from a seed
    /// fails with [`StorageError::AccountKindMismatch`], so neither is replaced.
    ///
    /// The default returns [`StorageError::OperationUnsupported`].
    ///
    /// `not_retryable` on another account, an unrepresentable key, or storage that is not
    /// open. `requires_operator` on migration failure, a network or account kind mismatch, or
    /// a backend that does not implement it. `retryable` on transient I/O.
    async fn recreate_with_ufvk_account(
        &self,
        ufvk: &Ufvk,
        prior_chain_state: TreeStateArtifact,
    ) -> Result<AccountId, StorageError> {
        let _ = (ufvk, prior_chain_state);
        Err(StorageError::OperationUnsupported {
            operation: "recreate_with_ufvk_account",
        })
    }

    /// Returns the stored Unified Full Viewing Key of `account_id`, tagged with
    /// [`Self::network`].
    ///
    /// Reads the key the account was created with; it never touches seed material. The
    /// default returns [`StorageError::OperationUnsupported`], because no other method of
    /// this trait can supply the key.
    ///
    /// `not_retryable` on unknown account or an account without a UFVK. `requires_operator`
    /// on a backend that does not implement it. `retryable` on transient I/O.
    async fn get_account_ufvk(&self, account_id: AccountId) -> Result<Ufvk, StorageError> {
        let _ = account_id;
        Err(StorageError::OperationUnsupported {
            operation: "get_account_ufvk",
        })
    }

    /// Generates, persists, and marks as exposed the next-available Unified Address for
    /// `account_id` with shielded receivers only. The address can omit Sapling if the
    /// diversifier is invalid for that pool. Check the receivers before advertising support
    /// for a particular pool. The transparent gap limit does not apply.
    ///
    /// `not_retryable` on unknown account. `retryable` on transient I/O.
    async fn derive_next_address(
        &self,
        account_id: AccountId,
    ) -> Result<UnifiedAddress, StorageError>;

    /// Generates a Unified Address with all receivers available to the account.
    ///
    /// For accounts with a P2PKH key, SQLite selects an unexposed index in the configured
    /// external window that can derive every requested receiver. The window advances
    /// once a payment to an address issued after the last settled one has 100 confirmations.
    /// [`Self::derive_next_address`] omits transparent receivers.
    ///
    /// `not_retryable` on gap-limit exhaustion ([`StorageError::TransparentGapLimitReached`]) or
    /// unknown account; `retryable` on transient I/O.
    async fn derive_next_address_with_transparent(
        &self,
        account_id: AccountId,
    ) -> Result<UnifiedAddress, StorageError>;

    /// Returns every wallet-owned transparent receiver that should be refreshed from the
    /// chain source.
    ///
    /// Wraps `WalletRead::get_transparent_receivers` for every wallet account. The caller
    /// queries the chain source by `script_pub_key_bytes`, then records the resulting UTXOs
    /// through [`Self::record_transparent_utxos`].
    ///
    /// `not_retryable` on unknown account or schema errors; `retryable` on transient I/O.
    async fn list_transparent_receivers(&self)
    -> Result<Vec<TransparentReceiverRow>, StorageError>;

    /// Records transparent UTXOs discovered from a chain source, batching every row into one
    /// `SQLite` transaction.
    ///
    /// Wraps `WalletWrite::put_received_transparent_utxo` inside `WalletDb::transactionally`.
    /// The operation is idempotent at the upstream wallet database boundary: recording a UTXO
    /// that already exists returns success without duplicating spendable funds. After a
    /// nonempty write, the SQLite backend restores active PCZT reservations before the next
    /// storage operation. If that step fails, the rows are already stored and safe to retry.
    ///
    /// `min_scanned_height`, when set, guards the whole batch against a reorg rewind landing
    /// between the caller's chain read and this write. The guard and the write share one
    /// storage step. [`StorageError::ScanFrontierReceded`] rejects the write unless
    /// the wallet's `fully_scanned_height` is still at or above `min_scanned_height` at write
    /// time. Pass `None` when the caller holds no scan-frontier floor to protect.
    ///
    /// `not_retryable` on malformed output scripts or schema errors; `restartable` on a
    /// receded scan frontier; `retryable` on transient I/O.
    async fn record_transparent_utxos(
        &self,
        min_scanned_height: Option<BlockHeight>,
        utxos: Vec<TransparentUtxoRow>,
    ) -> Result<u64, StorageError>;

    /// Records one transparent receiver's complete unspent set, then retires the receiver's
    /// recorded outputs that the set no longer contains.
    ///
    /// Records every output in `unspent_set` as [`Self::record_transparent_utxos`] does, under
    /// the same `min_scanned_height` guard. The SQLite backend restores reservations before
    /// retiring outputs. The guard covers retirement too. An output at the receiver's script
    /// that the set omits is retired when all of these hold:
    ///
    /// - its producing transaction is mined at or below `unspent_set.observed_at_height`, so
    ///   the set's epoch could see it. An output known only from the mempool, or mined above
    ///   that height, is left alone.
    /// - no transaction that is mined, or whose expiry has not passed, spends it or any other
    ///   output of its producing transaction. An output the wallet's own send consumed keeps
    ///   its spend record instead, and a mined spend of a sibling output proves the producing
    ///   transaction is in the chain.
    /// - the wallet holds no shielded note from the producing transaction and records no
    ///   spend by it, so no block scan attests the transaction's place in the chain.
    /// - every wallet output of the producing transaction is at the receiver's script.
    ///   Un-mining a transaction that also pays another receiver would retire that
    ///   receiver's output on this receiver's evidence, so such a transaction is left alone.
    ///
    /// A source omits such an output once a reorg replaced the block that mined it, including
    /// a block below the wallet's scanned height: rescanning that height cannot un-mine a
    /// transaction with no shielded part. Retiring un-mines the producing transaction, as a
    /// rewind below its height does, so the output leaves every balance and proposal while
    /// its row stays. A later set that reports the output again records it again at the
    /// reported height.
    ///
    /// `not_retryable` on a set from another network, malformed output scripts, or schema
    /// errors; `restartable` on a receded scan frontier; `retryable` on transient I/O.
    async fn record_transparent_unspent_set(
        &self,
        min_scanned_height: Option<BlockHeight>,
        unspent_set: TransparentUnspentSet,
    ) -> Result<TransparentUnspentSetRecorded, StorageError>;

    /// Returns the network this storage instance was opened for.
    fn network(&self) -> Network;

    /// Returns the storage backend kind for the wallet capability descriptor. Default is
    /// [`StorageKind::Custom`]; first-party implementations override.
    fn kind(&self) -> StorageKind {
        StorageKind::Custom
    }

    /// Loads the Sapling proving parameters this storage proves and verifies with.
    ///
    /// `Wallet::prove_pczt` awaits this only when it creates a Sapling proof. The default reads
    /// `sapling-spend.params` and `sapling-output.params` from the platform-default parameter
    /// directory. [`Sqlite`](crate::Sqlite) does the same unless paths were configured through
    /// `SqliteOptions::with_sapling_proving_parameters`; it then reads only those files and
    /// never falls back to the default directory. Both check each file's size and `BLAKE2b`
    /// digest before loading it, and read about 50 MB on every call on the Tokio blocking pool,
    /// so the caller's runtime thread stays free. An override may load the parameters from any
    /// source, but must not block the runtime thread that polls it.
    ///
    /// `requires_operator`: fails with [`StorageError::ProverUnavailable`] when a file is
    /// missing, unreadable, or not the expected parameters. `retryable`: fails with
    /// [`StorageError::BlockingTaskFailed`] when the blocking task is cancelled or panics. The
    /// wallet reports any failure of this method as `PcztError::ProverUnavailable`.
    async fn resolve_sapling_prover(&self) -> Result<LocalTxProver, StorageError> {
        crate::sqlite::resolve_sapling_prover_on_blocking_pool(None).await
    }

    /// Returns this storage's verified-birthday account setup, or `None` when the backend
    /// cannot hold a wallet to a checked first scan.
    ///
    /// The default is `None`. `Sqlite` returns itself.
    fn checked_birthdays(&self) -> Option<&dyn CheckedBirthdayStorage> {
        None
    }

    /// Scans `request.blocks` into the wallet, persisting decrypted notes and updating the
    /// chain tip.
    ///
    /// Drives `zcash_client_backend::data_api::chain::scan_cached_blocks` against the
    /// wallet's internal database. The caller drains compact blocks from a `ChainSource`
    /// and supplies the corresponding `ChainState` for the block immediately below
    /// `request.from_height`.
    ///
    /// `not_retryable` on malformed blocks or chain-state mismatch; `retryable` on transient I/O.
    /// `requires_operator` with [`StorageError::VerifiedBirthdayPending`] while a verified
    /// birthday awaits its checked first scan.
    async fn scan_blocks(&self, request: ScanRequest) -> Result<ScanResult, StorageError>;

    /// Moves the chain tip to `chain_tips` and scans `request.blocks` in one step, so no read
    /// sees the new tip before the blocks that reach it are scanned.
    ///
    /// Runs [`Self::update_chain_tip`] with `chain_tips.visible`, [`Self::record_chain_tips`],
    /// and [`Self::scan_blocks`] with nothing in between. While a recorded tip is ahead of the
    /// scanned blocks, `zcash_client_sqlite` treats every note in the commitment-tree shard the
    /// unscanned blocks fall in as lacking a witness, so balances and proposals would leave
    /// those notes out until the scan caught up. The caller passes blocks that run from the
    /// wallet's scanned frontier to `chain_tips.visible`.
    ///
    /// `not_retryable` on invalid chain tips, malformed blocks, or chain-state mismatch;
    /// `retryable` on transient I/O. `requires_operator` with
    /// [`StorageError::VerifiedBirthdayPending`], before recording any tip, while a verified
    /// birthday awaits its checked first scan.
    async fn scan_blocks_to_tip(
        &self,
        chain_tips: ChainTips,
        request: ScanRequest,
    ) -> Result<ScanResult, StorageError>;

    /// Scans `request.blocks` like [`Self::scan_blocks`], and keeps the scan only if it ends at
    /// `expected`, a tree state the caller verified against the network.
    ///
    /// Before scanning, the batch must hold at least one block, its first block must sit at
    /// `request.from_height` with `request.from_state`'s block as its parent. Successive
    /// blocks must be contiguous and linked by their parent hashes. The last
    /// block must match `expected`'s height, hash, and time. After scanning, in the same
    /// storage transaction, the wallet must hold `expected`'s block at `expected.height`, and
    /// each pool's tree size and root must match the final frontier in `expected`.
    /// An absent or empty frontier requires a pool with no note commitments.
    ///
    /// A failed check commits nothing: the wallet keeps no scanned block, note, commitment
    /// tree change, or scan-queue progress from the call.
    ///
    /// While a verified birthday is pending (see [`CheckedBirthdayStorage`]), the scan must
    /// start at the birthday from the verified prior block. A scan that starts elsewhere
    /// returns [`StorageError::VerifiedBirthdayPending`], and one whose starting state names
    /// another prior block returns [`StorageError::ScanStateMismatch`] for `prior.block_hash`.
    /// The scan that passes every check completes the birthday in the same transaction; a
    /// failed one leaves it pending.
    ///
    /// The default implementation returns [`StorageError::ScanToStateUnsupported`] without
    /// scanning, so a backend that cannot check the result never commits an unchecked scan.
    ///
    /// Malformed input returns [`StorageError::ScanArtifactInvalid`]. A conflict with
    /// the wallet's chain may require a reorg retry. A disagreement with the verified
    /// block or its roots returns [`StorageError::ScanStateMismatch`] and requires
    /// operator attention.
    async fn scan_blocks_to_state(
        &self,
        request: ScanRequest,
        expected: TreeStateArtifact,
    ) -> Result<ScanResult, StorageError> {
        drop((request, expected));
        Err(StorageError::ScanToStateUnsupported)
    }

    /// Returns the scan ranges the wallet wants scanned, highest priority first.
    ///
    /// Wraps `WalletRead::suggest_scan_ranges`. A `Verify`-priority range, when present, is
    /// always first; it must be scanned before any other range to catch reorgs. The ranges
    /// are aligned to commitment-tree subtree boundaries, so the chain state for
    /// `range.start - 1` is always available at a real frontier.
    async fn suggest_scan_ranges(&self) -> Result<Vec<ScanRange>, StorageError>;

    /// Records commitment-tree subtree roots for `pool`, starting at subtree index
    /// `start_index`. Each entry is `(subtree_end_height, 32-byte root hash)`.
    ///
    /// Wraps `WalletCommitmentTrees::put_{sapling,orchard,ironwood}_subtree_roots`. Priming these is
    /// what lets the wallet witness notes in a subtree without scanning every block it spans,
    /// and is a prerequisite for `suggest_scan_ranges` to plan subtree-aligned work.
    async fn put_subtree_roots(
        &self,
        pool: ShieldedPool,
        start_index: u64,
        roots: Vec<(BlockHeight, [u8; 32])>,
    ) -> Result<(), StorageError>;

    /// Returns the height the wallet has been fully scanned to, or `None` for a fresh wallet.
    async fn fully_scanned_height(&self) -> Result<Option<BlockHeight>, StorageError>;

    /// Computes the wallet's Sapling, Orchard, and Ironwood note-commitment tree roots at the
    /// highest scanned block, or at the birthday tree state when no block is scanned.
    async fn commitment_tree_roots(&self) -> Result<CommitmentTreeRoots, StorageError>;

    /// Computes the wallet's note-commitment tree roots at the scanned block at `height`.
    ///
    /// Each root covers only the leaves up to that block, so later leaves and backfilled
    /// subtree roots do not contribute. The roots equal the chain's tree-state roots at
    /// `height` if and only if the wallet assembled the tree correctly; a mismatch means a
    /// corrupt tree and a bad spend anchor.
    ///
    /// A pool is `None` when its tree is empty at `height`, or when the tree no longer
    /// separates the leaves of that block from later ones. The second case happens when a
    /// scan meets a range scanned earlier: the tree checked the joined nodes against each
    /// other as it merged them. Every pool is `None` when `height` is not scanned.
    ///
    /// The default implementation answers only for the highest scanned block, from
    /// [`Self::commitment_tree_roots`]. Below that block every pool is `None`, so the wallet
    /// cannot compare a range scanned under the tip with the chain. Implement it to check
    /// those ranges too.
    async fn commitment_tree_roots_at(
        &self,
        height: BlockHeight,
    ) -> Result<CommitmentTreeRoots, StorageError> {
        let highest_roots = self.commitment_tree_roots().await?;
        // Read last: a scan that advanced in between must not pass off later roots as `height`'s.
        if self.find_highest_scanned_height().await? == Some(height) {
            Ok(highest_roots)
        } else {
            Ok(CommitmentTreeRoots::default())
        }
    }

    /// Decodes source-neutral tree-state frontiers and returns their exact final roots.
    ///
    /// The conversion into librustzcash's private chain-state representation remains inside
    /// the storage boundary. `not_retryable` when the artifact is malformed or for another
    /// network.
    async fn tree_state_roots(
        &self,
        tree_state: TreeStateArtifact,
    ) -> Result<CommitmentTreeRoots, StorageError>;

    /// Returns the account's birthday height, the earliest block the operator-configured
    /// account expects to receive funds at. `Wallet::sync` starts from this height on a
    /// fresh wallet (rather than genesis) to keep cold sync proportional to the operator's
    /// real receive window, and a full rebuild of derived state rescans from it.
    ///
    /// Wraps `WalletRead::get_wallet_birthday`. Return [`StorageError::AccountNotFound`]
    /// for an empty database. Wallet creation uses this distinction before sealing a seed.
    ///
    /// `not_retryable` on missing account; `retryable` on transient I/O.
    async fn account_birthday(&self) -> Result<BlockHeight, StorageError>;

    /// Builds a ZIP-317 conventional-fee proposal for `request`, creates the signed
    /// transactions via `zcash_client_backend::data_api::wallet::create_proposed_transactions`,
    /// and returns the raw transaction bytes (one per step) for the caller to submit via
    /// a `Submitter` (see `zally_chain::Submitter`).
    ///
    /// The storage layer asks librustzcash to lock the proposal's inputs until transaction
    /// creation persists the spends. Failed builds release those locks before returning.
    ///
    /// The storage layer constructs a `LocalTxProver` from the paths configured through
    /// `SqliteOptions::with_sapling_proving_parameters`, or from the platform-default
    /// parameter directory when no paths are configured. Returns
    /// `StorageError::ProverUnavailable` if either required parameter file is absent.
    ///
    /// `not_retryable` on insufficient balance or invalid recipient; `retryable` on
    /// transient I/O.
    async fn prepare_payment(
        &self,
        request: ProposalPaymentRequest,
        seed: &SeedMaterial,
    ) -> Result<Vec<PreparedTransaction>, StorageError>;

    /// Shields wallet-owned transparent UTXOs into the account's internal shielded receiver.
    ///
    /// Wraps `zcash_client_backend::data_api::wallet::shield_transparent_funds` using ZIP-317
    /// conventional fees and the default ZIP-315 confirmations policy. The storage layer
    /// selects from the account's known transparent receivers; the wallet layer is responsible
    /// for refreshing transparent UTXOs from a chain source before calling this method.
    /// Every transparent input needs 100 confirmations at the lower of the wallet's chain tip
    /// and [`ShieldTransparentRequest::source_tip_height`].
    ///
    /// `not_retryable` on insufficient transparent funds, unknown account, or missing
    /// transparent receivers; `requires_operator` on missing Sapling params; `retryable` on
    /// transient I/O.
    async fn shield_transparent_funds(
        &self,
        request: ShieldTransparentRequest,
        seed: &SeedMaterial,
    ) -> Result<Vec<PreparedTransaction>, StorageError>;

    /// Builds a ZIP-317 conventional-fee proposal for `request` against the wallet's
    /// available shielded notes and transparent UTXOs.
    ///
    /// Calls `zcash_client_backend::data_api::wallet::propose_standard_transfer_to_address`
    /// against the wallet DB. The returned `ProposalSummary` is the Zally-facing view of the
    /// upstream `Proposal`; storage retains no proposal state between calls.
    ///
    /// `not_retryable` on insufficient balance or invalid recipient; `retryable` on transient
    /// I/O.
    async fn propose_payment(
        &self,
        request: ProposalPaymentRequest,
    ) -> Result<ProposalSummary, StorageError>;

    /// Builds a ZIP-317 conventional-fee proposal that pays every payment of `request` from
    /// `account_id` in one transaction, and summarizes it.
    ///
    /// Selects inputs as [`Self::propose_payment`] does. The summary's `total_zat` is the sum
    /// of the payment amounts, `fee_zat` the fee of that one transaction, and `output_count`
    /// the number of payments. Refuses a request librustzcash can only pay with more than one
    /// transaction, such as one paying a ZIP 320 TEX address, and one whose transaction
    /// exceeds a ZIP 218 limit. Storage retains no proposal state between calls.
    ///
    /// The default implementation returns [`StorageError::OperationUnsupported`].
    ///
    /// `not_retryable` on insufficient balance, an invalid recipient, or a request that needs
    /// more than one transaction; `retryable` on transient I/O.
    async fn propose_payments(
        &self,
        _account_id: AccountId,
        _request: TransactionRequest,
    ) -> Result<ProposalSummary, StorageError> {
        Err(StorageError::OperationUnsupported {
            operation: "propose_payments",
        })
    }

    /// Builds, signs, and stores the one transaction that pays every payment of `request`
    /// from `account_id`, and returns it ready to broadcast.
    ///
    /// Builds the proposal of [`Self::propose_payments`] with its inputs locked, as
    /// [`Self::prepare_payment`] does, and releases the locks on any failure. A request that
    /// needs more than one transaction or exceeds a ZIP 218 limit is refused before a
    /// transaction is created, so nothing is stored for it.
    ///
    /// The default implementation returns [`StorageError::OperationUnsupported`].
    ///
    /// `not_retryable` on insufficient balance, an invalid recipient, or a request that needs
    /// more than one transaction; `requires_operator` on missing Sapling parameters;
    /// `retryable` on transient I/O and on inputs a concurrent proposal locked.
    async fn prepare_payments(
        &self,
        _account_id: AccountId,
        _request: TransactionRequest,
        _seed: &SeedMaterial,
    ) -> Result<PreparedTransaction, StorageError> {
        Err(StorageError::OperationUnsupported {
            operation: "prepare_payments",
        })
    }

    /// Builds the ZIP-317 proposal that pays every spendable note of `request.source_pool`
    /// to `request.recipient` in one transaction, less its fee, and summarizes it.
    ///
    /// Wraps `zcash_client_backend::data_api::wallet::propose_send_max_transfer` with the
    /// default confirmations policy, `MaxSpendMode::MaxSpendable`, and
    /// `LockedInputPolicy::Exclude`: notes that are not yet spendable, and notes a proposal or
    /// PCZT has locked, stay in the pool. Notes of other pools and transparent funds are never
    /// selected. The summary's `total_zat` is what the recipient receives and `fee_zat` the
    /// transaction's fee; together they are the value the sweep spends.
    ///
    /// Refuses the sweep while the account has an active dispense hold
    /// ([`ProposalRejectionKind::HoldsOutstanding`](crate::ProposalRejectionKind::HoldsOutstanding)),
    /// when nothing remains for the recipient after the fee (insufficient funds), when the
    /// proposal needs more than one transaction, and when its transaction exceeds the block
    /// size or a ZIP 218 limit. Nothing is locked or recorded.
    ///
    /// The default implementation returns [`StorageError::OperationUnsupported`].
    ///
    /// `not_retryable` on the refusals above; `retryable` on transient I/O.
    async fn propose_shielded_sweep(
        &self,
        _request: ShieldedSweepRequest,
    ) -> Result<ProposalSummary, StorageError> {
        Err(StorageError::OperationUnsupported {
            operation: "propose_shielded_sweep",
        })
    }

    /// Builds, signs, and stores the sweep of [`Self::propose_shielded_sweep`] only if it pays
    /// exactly `approved_total_zat` to the recipient and `approved_fee_zat` in fee, and
    /// returns it ready to broadcast.
    ///
    /// The hold check and input selection run in the same storage step that locks the
    /// selected notes, so no hold created in between goes unseen. A sweep that differs from
    /// the approval fails with
    /// [`ProposalRejectionKind::QuoteChanged`](crate::ProposalRejectionKind::QuoteChanged),
    /// carrying the current amount and fee. Every refusal after the notes are locked,
    /// including that one, releases them before returning, so nothing is stored.
    ///
    /// The default implementation returns [`StorageError::OperationUnsupported`].
    ///
    /// `not_retryable` on the refusals of [`Self::propose_shielded_sweep`] and on a changed
    /// quote; `requires_operator` on missing Sapling parameters; `retryable` on transient I/O
    /// and on inputs a concurrent proposal locked.
    async fn prepare_shielded_sweep(
        &self,
        _request: ShieldedSweepRequest,
        _approved_total_zat: Zatoshis,
        _approved_fee_zat: Zatoshis,
        _seed: &SeedMaterial,
    ) -> Result<PreparedTransaction, StorageError> {
        Err(StorageError::OperationUnsupported {
            operation: "prepare_shielded_sweep",
        })
    }

    /// Builds an unsigned PCZT (raw bytes) for `request` by composing
    /// `propose_standard_transfer_to_address` and
    /// `zcash_client_backend::data_api::wallet::create_pczt_from_proposal`.
    ///
    /// When `target_expiry_height` is set, the caller-supplied value lands on
    /// `Global::expiry_height` before the upstream IO Finalizer step. The IO
    /// Finalizer signs every dummy orchard action with its `dummy_sk` against
    /// the shielded sighash computed from that global and then consumes
    /// `dummy_sk`. Setting expiry post-finalization (via a wire-format Updater)
    /// would invalidate those dummy signatures with no recovery path, so this
    /// is the only stage at which the caller can pin a value.
    ///
    /// The selected inputs stay excluded from other proposals through the later of the
    /// PCZT's expiry and the original lock window. An explicit expiry of zero keeps them
    /// excluded until the owner releases the inputs or extraction stores the spend.
    ///
    /// The returned bytes are not yet authorized; the wallet layer wraps them as
    /// `zally_pczt::PcztBytes` and routes through the `Signer` role before extraction.
    ///
    /// `not_retryable` on insufficient balance or invalid recipient; `retryable` on transient
    /// I/O.
    async fn create_pczt(
        &self,
        request: ProposalPaymentRequest,
        target_expiry_height: Option<BlockHeight>,
    ) -> Result<Vec<u8>, StorageError>;

    /// Releases the exact proposal inputs held for a PCZT that will not be completed.
    ///
    /// Zally-created PCZTs carry an opaque lock-owner token while the storage backend
    /// retains the matching output references. The operation is idempotent after the
    /// first successful release. Extraction transfers the reservation to the transaction,
    /// so abandoning a copy of the proposal no longer releases those inputs. PCZTs created
    /// outside this storage backend are rejected.
    ///
    /// `not_retryable` on malformed or foreign PCZTs; `retryable` on transient storage I/O.
    async fn abandon_pczt(&self, pczt_bytes: Vec<u8>) -> Result<(), StorageError>;

    /// Extracts a finalised PCZT, persists the resulting transaction in the wallet DB, and
    /// returns its raw bytes plus `tx_id`.
    ///
    /// Wraps `zcash_client_backend::data_api::wallet::extract_and_store_transaction_from_pczt`.
    /// Any Sapling spend or output requires Sapling verifying keys, even when all
    /// proofs are present. `SQLite` loads the keys from the parameter files selected by
    /// `SqliteOptions::with_sapling_proving_parameters`, or from the platform's default
    /// directory. A PCZT without a Sapling bundle needs neither file.
    ///
    /// `not_retryable` on malformed PCZTs or missing authorizations; `requires_operator` on
    /// missing parameters; `retryable` on transient I/O.
    async fn extract_and_store_pczt(
        &self,
        pczt_bytes: Vec<u8>,
    ) -> Result<PreparedTransaction, StorageError>;

    /// Returns the finalized PCZT bytes retained when `tx_id` was extracted, or `None` when
    /// the transaction predates disclosure-source retention or was not created through PCZT.
    ///
    /// The returned bytes contain wallet-sensitive proving material and must never be logged.
    ///
    /// `not_retryable` on malformed stored rows; `retryable` on transient storage I/O.
    async fn find_finalized_pczt_bytes(&self, tx_id: TxId)
    -> Result<Option<Vec<u8>>, StorageError>;

    /// Returns the [`TxId`] previously recorded for `key`, or `None` when the key has not
    /// been used or its transaction was judged unmineable by
    /// [`WalletStorage::record_unmineable_transaction`]. Backed by a Zally-owned
    /// `ext_zally_idempotency` table colocated with the wallet database.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn find_idempotent_submission(
        &self,
        key: &IdempotencyKey,
    ) -> Result<Option<TxId>, StorageError>;

    /// Records `(key, tx_id)` so subsequent [`WalletStorage::find_idempotent_submission`]
    /// calls with the same `key` return the same `tx_id`.
    ///
    /// A key whose transaction was judged unmineable is rebound to `tx_id`, the replacement.
    /// Returns [`StorageError::IdempotencyKeyConflict`] when `key` is still bound to a
    /// different `tx_id`; the wallet layer should surface the prior `tx_id` to the caller
    /// rather than overwrite the ledger.
    ///
    /// `not_retryable` on conflict; `retryable` on transient I/O.
    async fn record_idempotent_submission(
        &self,
        key: IdempotencyKey,
        tx_id: TxId,
    ) -> Result<(), StorageError>;

    /// Returns every wallet-owned transaction whose mined height lies in the inclusive range
    /// `[start, end]`, paired with that height. The order is ascending by mined height.
    ///
    /// Reads `zcash_client_sqlite`'s `transactions.mined_height` column directly through a
    /// side `SQLite` connection; the column is the canonical "confirmed at this height"
    /// indicator. Used by [`crate::WalletStorage`] consumers to drive `TransactionConfirmed`
    /// events after each scan advances the wallet.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn wallet_tx_ids_mined_in_range(
        &self,
        start: BlockHeight,
        end: BlockHeight,
    ) -> Result<Vec<(TxId, BlockHeight)>, StorageError>;

    /// Returns the visible tip recorded by the most recent sync, or `None` for a fresh wallet
    /// that has never recorded a tip.
    ///
    /// Decoupled from `fully_scanned_height`: a sync that fetched zero compact blocks still
    /// records a visible tip if the chain source reported one. Used to detect reorgs by
    /// comparing the current visible tip against the recorded visible tip.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn find_visible_tip(&self) -> Result<Option<BlockHeight>, StorageError>;

    /// Returns the visible/settled pair recorded by the most recent sync in one read.
    async fn find_chain_tips(&self) -> Result<Option<ChainTips>, StorageError>;

    /// Returns the settled finality watermark recorded by the most recent sync.
    async fn find_settled_tip(&self) -> Result<Option<BlockHeight>, StorageError>;

    /// Atomically records one source-authenticated visible/settled tip pair.
    ///
    /// Rejects `settled_tip > visible_tip` before mutating storage.
    async fn record_chain_tips(
        &self,
        visible_tip: BlockHeight,
        settled_tip: BlockHeight,
    ) -> Result<(), StorageError>;

    /// Informs the underlying `WalletDb` of the raw chain tip so transaction proposals
    /// compute a valid `expiry_height` against the live chain.
    ///
    /// This sets the chain tip used for proposal and expiry math only; it does not scan
    /// blocks. The wallet still scans only up to the chain source's finalized height (see
    /// [`Self::scan_blocks`]). Without this call the `WalletDb` would believe the tip is the
    /// last scanned (finalized) height and build transactions whose expiry has already
    /// passed by the time they reach the network.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn update_chain_tip(&self, tip_height: BlockHeight) -> Result<(), StorageError>;

    /// Returns every unspent Sapling, Orchard, and Ironwood note owned by `account_id` against
    /// `target_height` (typically the wallet's current chain tip). Spent notes, locked
    /// notes, and notes whose producing transaction has not yet mined are excluded.
    ///
    /// Wraps `zcash_client_backend::data_api::InputSource::select_unspent_notes`. Confirmation
    /// count is not computed here; callers derive it from `mined_height` against their own
    /// tip-of-interest.
    ///
    /// `not_retryable` on unknown account or schema errors; `retryable` on transient I/O.
    async fn list_unspent_shielded_notes(
        &self,
        account_id: AccountId,
        target_height: BlockHeight,
    ) -> Result<Vec<UnspentShieldedNoteRow>, StorageError>;

    /// Returns every shielded note that the default ZIP 315 proposal policy can select for
    /// `account_id` in a transaction targeting `target_height` (typically the current chain
    /// tip plus one).
    ///
    /// Unlike [`Self::list_unspent_shielded_notes`], this applies the proposal selector's
    /// confirmation, witness, and anchor eligibility checks. Callers use this method when an
    /// amount advertised as spendable must also be immediately reservable and executable.
    ///
    /// `not_retryable` on unknown account or schema errors; `retryable` on transient I/O.
    async fn list_spendable_shielded_notes(
        &self,
        account_id: AccountId,
        target_height: BlockHeight,
    ) -> Result<Vec<UnspentShieldedNoteRow>, StorageError>;

    /// Returns every Unified Address previously exposed for `account_id`, in derivation
    /// order (ascending by exposure height, then by diversifier index).
    ///
    /// Read-only counterpart to [`Self::derive_next_address`] and
    /// [`Self::derive_next_address_with_transparent`]. Calling this method never advances
    /// a diversifier index and never burns a transparent gap-limit slot.
    ///
    /// `not_retryable` on unknown account or schema errors; `retryable` on transient I/O.
    async fn list_exposed_addresses(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<ExposedAddressRow>, StorageError>;

    /// Records the transparent inputs of a wallet-owned transaction about to be broadcast.
    ///
    /// Used by the spend path immediately before `zally_chain::Submitter::submit`, so an
    /// accepted broadcast remains visible if the process exits before the submit call returns.
    /// The recorded rows back [`Self::list_pending_broadcast_inputs`]. They do not override
    /// librustzcash input selection.
    ///
    /// Inserts are idempotent on `(broadcast_tx_id, outpoint_tx_id, outpoint_index)`: a
    /// second call with the same triple replaces the prior `broadcast_at_*` fields.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn record_pending_broadcast_inputs(
        &self,
        record: PendingBroadcastRecord,
    ) -> Result<(), StorageError>;

    /// Records a send before any of its transactions is submitted: binds `key` to `tx_id`,
    /// the transaction that pays, records the transactions in `records` as the send's steps in
    /// the order given, which is submission order, and records each one's pending-broadcast
    /// inputs, in one storage transaction.
    ///
    /// Recording first means a lost submit acknowledgement, or a crash between the broadcast
    /// and any later write, cannot let a retry with the same key build and pay a second
    /// transaction: the retry finds the key bound. A binding whose transaction is never
    /// mined is freed by [`Self::record_unmineable_transaction`]. Rebinding follows
    /// [`Self::record_idempotent_submission`].
    ///
    /// `not_retryable` on `IdempotencyKeyConflict` or schema errors; `retryable` on transient
    /// I/O.
    async fn record_pending_submission(
        &self,
        key: IdempotencyKey,
        tx_id: TxId,
        records: Vec<PendingBroadcastRecord>,
    ) -> Result<(), StorageError>;

    /// Returns the steps of the send whose idempotency key is bound to `tx_id`, in submission
    /// order and ending with `tx_id`, or `tx_id` alone when no steps were recorded for it.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn list_send_steps(&self, tx_id: TxId) -> Result<Vec<crate::SendStepRow>, StorageError>;

    /// Records a pending broadcast that the chain source reports mined at
    /// `confirmed_at_height` although the wallet's scan did not recognize it.
    ///
    /// Stores the transaction in `zcash_client_sqlite` as mined at that height, with whatever
    /// outputs and spends of the wallet it carries, and drops its pending-broadcast and
    /// reverted-broadcast rows. Its idempotency key stays bound.
    ///
    /// `not_retryable` on a transaction that does not parse or on schema errors; `retryable`
    /// on transient I/O.
    async fn record_confirmed_broadcast(
        &self,
        raw_tx_bytes: Vec<u8>,
        confirmed_at_height: BlockHeight,
    ) -> Result<(), StorageError>;

    /// Stores the carried steps of every unsettled send in `zcash_client_sqlite`, in
    /// submission order, and returns the paying transactions of every send the scan may pass
    /// without recognizing it mined.
    ///
    /// A multi-step send's paying step spends an output of the step before it. A rescan
    /// recognizes that spend only if it already knows the output, which it does not when both
    /// steps are mined in the same block, so a mined payment would read as never mined.
    /// Storing the steps first lets the rescan match it. Every step is stored again on each
    /// call until the paying step is mined, including one already seen mined.
    ///
    /// A send whose earlier steps' outputs a call cannot record as the wallet's is marked, and
    /// so is one whose steps fail to store or check for a reason a retry would repeat, such as
    /// bytes that do not parse. The mark stays until the send is released, because the scan
    /// that followed may already have passed its paying step. A send in the result must never
    /// be judged unmineable from the wallet's scan.
    ///
    /// A transient database failure while storing or checking a send marks nothing; the call
    /// then fails, after settling the other sends, so the caller does not scan without that
    /// send's outputs, and the next call tries it again.
    ///
    /// `retryable` when the database is busy or locked, out of space or memory, or an I/O
    /// call fails; `not_retryable` on schema errors.
    async fn store_carried_send_steps(&self) -> Result<Vec<TxId>, StorageError>;

    /// Undoes [`Self::record_pending_submission`] for transactions that can never be mined:
    /// drops the idempotency bindings that still name any of `tx_ids`, their
    /// pending-broadcast inputs, and any reverted-broadcast rows a rebuild carried for them, in
    /// one storage transaction, so the wallet never submits them again.
    ///
    /// The caller passes only transactions no submitter received, or ones a node rejected
    /// for a reason that holds for every block. Releasing one that may still be mined would
    /// let its key pay twice.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn release_pending_submission(&self, tx_ids: Vec<TxId>) -> Result<(), StorageError>;

    /// Returns every pending broadcast input owned by `account_id` whose `broadcast_at_ms`
    /// is at or after `after_at_ms`. Older rows are filtered out so the caller does not
    /// need to apply the inflight-window cutoff itself.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn list_pending_broadcast_inputs(
        &self,
        account_id: AccountId,
        after_at_ms: u64,
    ) -> Result<Vec<PendingBroadcastInputRow>, StorageError>;

    /// Returns every wallet-owned broadcast whose fate the wallet has not settled, with the
    /// bytes the wallet stored for it, ordered by transaction ID.
    ///
    /// These are the transactions that still have pending-broadcast rows, mined or not, and
    /// the unmined transactions that an idempotency key still returns. The wallet retires the
    /// first kind once they are mined at a settled height, and judges whether either kind can
    /// still be mined. A transaction whose bytes the wallet does not hold is omitted.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn list_pending_broadcast_transactions(
        &self,
    ) -> Result<Vec<PendingBroadcastTransaction>, StorageError>;

    /// Drops every pending-broadcast row whose `broadcast_tx_id` appears in `tx_ids`.
    ///
    /// Called by `Wallet::sync` to retire pending entries whose spending transaction is mined
    /// at or below the height it judges pending broadcasts at.
    ///
    /// Returns the number of rows removed.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn clear_pending_broadcast_inputs_for_mined(
        &self,
        tx_ids: &[TxId],
    ) -> Result<u64, StorageError>;

    /// Records that `tx_id` can never be mined, as judged at `judged_height`.
    ///
    /// In one storage transaction, drops the transaction's pending-broadcast and
    /// reverted-broadcast rows, moves every idempotency key bound to it into a terminal state
    /// so the key's next send creates a replacement, and undoes the finalization of every
    /// hold finalized with it: the dispense did not happen. Each such hold becomes active
    /// again, or is released when another active hold already holds its request identifier.
    ///
    /// Returns the holds the call settled, or `None` when the transaction was already recorded
    /// and the call changed nothing. Callers report the verdict only on `Some`, so concurrent
    /// judges of one transaction report it once.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn record_unmineable_transaction(
        &self,
        tx_id: TxId,
        judged_height: BlockHeight,
    ) -> Result<Option<Vec<UnmineableHold>>, StorageError>;

    /// Returns the per-pool balance snapshot for `account_id`, anchored to the wallet's last
    /// persisted visible tip.
    ///
    /// Sapling, Orchard, and Ironwood values come from `WalletRead::get_wallet_summary`; the
    /// transparent mature/immature split applies ZIP-213 coinbase maturity directly against
    /// the `transparent_received_outputs` rows so the figure stays consistent with what
    /// `shield_transparent_funds` will accept as input. Unconfirmed wallet-owned spends are
    /// excluded from the totals so callers do not double-count outpoints already consumed
    /// by a still-pending broadcast.
    ///
    /// `not_retryable` on unknown account or schema errors; `retryable` on transient I/O.
    async fn get_account_balance(
        &self,
        account_id: AccountId,
    ) -> Result<AccountBalanceRow, StorageError>;

    /// Rewinds the wallet to exactly `chain_state`'s height because the blocks above it left
    /// the chain.
    ///
    /// Wraps `WalletWrite::truncate_to_chain_state`, which lands the wallet at exactly
    /// `chain_state.block_height()` at any depth: when the target lies below the oldest
    /// retained checkpoint it inserts the supplied frontier as a new checkpoint first. The
    /// caller fetches the chain state for the target from the chain source.
    ///
    /// The same database transaction records every wallet-sent transaction mined above the
    /// target in the reverted-broadcast ledger ([`Self::list_reverted_broadcasts`]) and, when
    /// `applied_cursor` is supplied, records it as the chain-event cursor. A crash therefore
    /// keeps either the prior wallet and cursor or every effect of the rewind.
    ///
    /// Returns the receives and transactions the truncation un-mined. Un-mined receives
    /// leave [`Self::list_shielded_receives_for_account`] until a scan mines them again.
    ///
    /// While a verified birthday is pending this returns
    /// [`StorageError::VerifiedBirthdayPending`] and preserves the verified predecessor
    /// and the cursor. Complete the checked scan or reset with a newly verified state.
    ///
    /// `not_retryable` on commitment-tree or schema errors; `retryable` on transient I/O.
    async fn revert_blocks_above(
        &self,
        chain_state: TreeStateArtifact,
        applied_cursor: Option<Vec<u8>>,
    ) -> Result<RevertedBlocks, StorageError>;

    /// Returns the highest block height the wallet has scanned, including blocks above a gap
    /// that [`Self::fully_scanned_height`] still waits on.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn find_highest_scanned_height(&self) -> Result<Option<BlockHeight>, StorageError>;

    /// Returns the hash of the block the wallet scanned at `height`, or `None` when the
    /// wallet holds no block there.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn find_scanned_block_hash(
        &self,
        height: BlockHeight,
    ) -> Result<Option<BlockHash>, StorageError>;

    /// Returns the opaque chain-event cursor recorded after the most recently applied chain
    /// event, if any.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn find_chain_event_cursor(&self) -> Result<Option<Vec<u8>>, StorageError>;

    /// Records `cursor_bytes` as the position after the most recently applied chain event.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn record_chain_event_cursor(&self, cursor_bytes: Vec<u8>) -> Result<(), StorageError>;

    /// Forgets the recorded chain-event cursor.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn clear_chain_event_cursor(&self) -> Result<(), StorageError>;

    /// Returns every wallet-sent transaction a rewind removed from the chain that is not yet
    /// reconciled, oldest reversion first.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn list_reverted_broadcasts(&self) -> Result<Vec<RevertedBroadcastRow>, StorageError>;

    /// Records that the reverted broadcast `tx_id` was submitted again at
    /// `resubmitted_at_ms`.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn record_reverted_broadcast_resubmitted(
        &self,
        tx_id: TxId,
        resubmitted_at_ms: u64,
    ) -> Result<(), StorageError>;

    /// Removes the reverted broadcast `tx_id` once the wallet has scanned it mined again.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn clear_reverted_broadcast(&self, tx_id: TxId) -> Result<(), StorageError>;

    /// Returns every Sapling, Orchard, and Ironwood note received in the inclusive height range
    /// `[from_height, to_height]`, regardless of current spent state.
    ///
    /// Powers the wallet's event stream: after a successful `scan_blocks` call the wallet
    /// looks up notes newly mined in the scanned range and emits one
    /// `ShieldedReceiveObserved` per row. Spent state is intentionally not filtered here
    /// so consumers see every receive that ever happened in the range, suitable for
    /// donation indexing and historical aggregation.
    ///
    /// `not_retryable` on missing account or schema errors; `retryable` on transient I/O.
    async fn received_shielded_notes_mined_in_range(
        &self,
        from_height: BlockHeight,
        to_height: BlockHeight,
    ) -> Result<Vec<ReceivedShieldedNoteRow>, StorageError>;

    /// Returns every Sapling, Orchard, and Ironwood note ever received by `account_id`, regardless
    /// of current spent state and regardless of when the note was mined.
    ///
    /// Powers operator-side replays that rebuild a downstream observation table from
    /// chain truth without coupling to the wallet's event stream. Each row carries the
    /// same provenance fields (`is_change`, `spent_our_inputs`) as the event-stream
    /// path, so the consumer can classify historical receives identically to live ones,
    /// and the diversifier index of the external address it paid, if recorded.
    ///
    /// `not_retryable` on unknown account or schema errors; `retryable` on transient I/O.
    async fn list_shielded_receives_for_account(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<ReceivedShieldedNoteRow>, StorageError>;

    /// Lists up to `max_row_count` mined transactions that affected `account_id`,
    /// newest first: by mined height, then by transaction ID bytes, both descending.
    ///
    /// Rows cover transactions mined at or below the listing's anchor. Without
    /// `continuation` the anchor is the wallet's fully scanned block. With it, the listing
    /// resumes strictly after `continuation.after` and keeps `continuation.anchor`, provided
    /// the wallet still holds that block at that height and is fully scanned through it.
    /// The rows, the anchor check, and the returned watermarks come from one storage step,
    /// so no write lands between them.
    ///
    /// Each row's `delta_zat` is the value the account received minus the value it spent in
    /// the transaction. Transparent activity the wallet did not observe is absent.
    ///
    /// The default implementation fails with
    /// [`StorageError::OperationUnsupported`].
    ///
    /// `restartable` on [`StorageError::TransactionHistoryAnchorReorganized`];
    /// `not_retryable` on an unknown account or wrong network; `requires_operator` without history;
    /// `retryable` on transient I/O.
    async fn list_transaction_history(
        &self,
        account_id: AccountId,
        continuation: Option<crate::TransactionHistoryContinuation>,
        max_row_count: u32,
    ) -> Result<crate::TransactionHistoryListing, StorageError> {
        let _ = (account_id, continuation, max_row_count);
        Err(StorageError::OperationUnsupported {
            operation: "list_transaction_history",
        })
    }

    /// Reads the text memo of one sent or received shielded output from storage.
    ///
    /// ZIP 302 empty, arbitrary, future, or invalid text memos return `Ok(None)`, as do
    /// unknown outputs and memos absent from compact scans. Indices are local to a pool.
    /// If multiple pools have an output at this index, the call returns `Ok(None)`.
    ///
    /// Use [`WalletStorage::find_shielded_receive_memo`] to specify the pool and account.
    ///
    /// `not_retryable` on schema errors. `retryable` on transient I/O.
    async fn read_text_memo(
        &self,
        tx_id: TxId,
        output_index: u16,
    ) -> Result<Option<String>, StorageError>;

    /// Returns the memo stored for the shielded note `note` names, or `None` while the wallet
    /// holds no memo bytes for it.
    ///
    /// Compact blocks carry no memos, so a note found by scanning has none until
    /// [`WalletStorage::record_shielded_receive_transaction`] stores its full transaction.
    /// Reads storage only.
    ///
    /// Fails with [`StorageError::ShieldedReceiveNotFound`] unless `note.account_id` received
    /// a note in `note.protocol` at `note.output_index` of `note.tx_id` mined at
    /// `note.mined_height`, so a note at the same index in another pool never answers.
    ///
    /// The default implementation returns [`StorageError::OperationUnsupported`].
    ///
    /// An unknown account, missing note, or network mismatch is `not_retryable`.
    /// Transient I/O is `retryable`. Unsupported storage requires operator action.
    async fn find_shielded_receive_memo(
        &self,
        note: ReceivedShieldedNoteId,
    ) -> Result<Option<MemoBytes>, StorageError> {
        let _ = note;
        Err(StorageError::OperationUnsupported {
            operation: "find_shielded_receive_memo",
        })
    }

    /// Stores the full transaction of the shielded note `note` names and returns the note's
    /// memo.
    ///
    /// `raw_tx_bytes` must be exactly the serialization of `note.tx_id`, and `block_hash` the
    /// hash of the block the caller confirmed holds it at `note.mined_height`. In the same
    /// storage step as the write, the call checks that the wallet still holds that block at
    /// that height and still records the note there, so a reorg rewind that landed while the
    /// caller read the transaction fails with [`StorageError::ShieldedReceiveBlockDiverged`]
    /// and writes nothing. Before storing a transaction, verify that the decrypted note at
    /// that output is the one the wallet scanned. A mismatch must leave the entire wallet
    /// unchanged. Received transactions enter no broadcast, idempotency, or hold ledger.
    ///
    /// The default implementation returns [`StorageError::OperationUnsupported`].
    ///
    /// An unknown account, missing note, or network mismatch is `not_retryable`.
    /// A block divergence is `restartable`. An inconsistent transaction or unsupported
    /// storage returns `requires_operator`. Transient I/O is `retryable`.
    async fn record_shielded_receive_transaction(
        &self,
        note: ReceivedShieldedNoteId,
        block_hash: BlockHash,
        raw_tx_bytes: Vec<u8>,
    ) -> Result<MemoBytes, StorageError> {
        let _ = (note, block_hash, raw_tx_bytes);
        Err(StorageError::OperationUnsupported {
            operation: "record_shielded_receive_transaction",
        })
    }

    /// Persists a fresh dispense reservation row, enforcing the
    /// "amount sum stays within spendable" invariant inside a single sqlite transaction.
    ///
    /// The storage layer rechecks `record.spendable_for_check_zat` against the live sum of
    /// active reservations for the same account before inserting; if the new row would
    /// push the total above `spendable_for_check_zat`, the call fails closed with
    /// [`StorageError::InsufficientFunds`].
    ///
    /// `request_id` is unique across active rows. A second call with the same
    /// `request_id` while a row exists returns
    /// [`StorageError::HoldRequestConflict`] so the wallet boundary can
    /// look up the existing reservation and surface it idempotently rather than
    /// double-reserve.
    ///
    /// `not_retryable` on `InsufficientFunds` and `HoldRequestConflict`;
    /// `retryable` on transient I/O.
    async fn create_hold(&self, record: HoldRecord) -> Result<(), StorageError>;

    /// Persists a fresh dispense reservation row like [`Self::create_hold`], checked against
    /// the spendable notes the account holds in the same storage step as the insert.
    ///
    /// The step reads the visible tip and selects the notes
    /// [`Self::list_spendable_shielded_notes`] returns for the next block, so it leaves out
    /// notes a stored transaction spends and notes a proposal or PCZT locks. Active
    /// reservations plus `record.amount_zat` must stay within the smaller of
    /// `record.spendable_for_check_zat` and those notes' value. A send, a PCZT, or a tip change
    /// that lands between the caller's read and this call therefore fails the reservation
    /// with [`StorageError::InsufficientFunds`] when the notes left no longer cover it.
    ///
    /// The default implementation delegates to [`Self::create_hold`], which checks only the
    /// caller's `spendable_for_check_zat`. A backend that can read its spendable notes in the
    /// same step as the insert overrides it.
    ///
    /// `not_retryable` on `InsufficientFunds`, `HoldRequestConflict`, and an unknown account;
    /// `retryable` on transient I/O.
    async fn create_hold_within_spendable_notes(
        &self,
        record: HoldRecord,
    ) -> Result<(), StorageError> {
        self.create_hold(record).await
    }

    /// Marks `hold_id` as released. The row stays in storage for audit; subsequent
    /// reads see `released_at_ms = Some(now)` and the reservation no longer contributes
    /// to `sum_active_dispense_reserved_zat`.
    ///
    /// Idempotent: a second call on the same identifier observes the prior
    /// `released_at_ms` and returns `Ok(())`. A row that was already finalized stays
    /// finalized; this method only updates `released_at_ms` when the row is still active.
    ///
    /// Returns [`StorageError::HoldNotFound`] when no row matches.
    ///
    /// `not_retryable` on `HoldNotFound`; `retryable` on transient I/O.
    async fn release_hold(&self, hold_id: HoldId, released_at_ms: u64) -> Result<(), StorageError>;

    /// Marks `hold_id` as finalized by a specific broadcast transaction.
    ///
    /// Idempotent: a second call with the same `tx_id` observes the prior
    /// `finalized_tx_id` and returns `Ok(())`. Calling with a different `tx_id` after a
    /// prior finalize is treated as a no-op as well, on the assumption that the caller
    /// is replaying a recovery path; the persisted `tx_id` is the authoritative one.
    ///
    /// Returns [`StorageError::HoldNotFound`] when no row matches.
    ///
    /// `not_retryable` on `HoldNotFound`; `retryable` on transient I/O.
    async fn finalize_hold(&self, hold_id: HoldId, tx_id: TxId) -> Result<(), StorageError>;

    /// Returns the persisted reservation row whose caller-supplied `request_id` matches,
    /// regardless of whether it is still active, finalized, or released.
    ///
    /// Powers idempotent reservation: when the wallet boundary observes a request id
    /// already recorded, it can return the prior reservation summary instead of trying
    /// to create a new row that would conflict.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn find_hold_by_request_id(
        &self,
        request_id: &IdempotencyKey,
    ) -> Result<Option<HoldRow>, StorageError>;

    /// Returns every active reservation row for `account_id`: rows with both
    /// `finalized_tx_id` and `released_at_ms` still `None`.
    ///
    /// Powers `Wallet::spendable_for_next_dispense` and the operator-facing view of
    /// what the wallet has currently locked.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn list_active_holds(&self, account_id: AccountId) -> Result<Vec<HoldRow>, StorageError>;

    /// Returns the sum of `amount_zat` across every active reservation row for
    /// `account_id`. Equivalent to summing the rows from
    /// [`Self::list_active_holds`] but avoids the per-row decode cost
    /// for the steady-state spendable-balance read path.
    ///
    /// `not_retryable` on schema errors; `retryable` on transient I/O.
    async fn sum_active_dispense_reserved_zat(
        &self,
        account_id: AccountId,
    ) -> Result<Zatoshis, StorageError>;
}
