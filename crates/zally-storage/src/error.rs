//! Errors returned by [`WalletStorage`](crate::WalletStorage) operations.

use zally_core::{BlockHeight, FailurePosture, Network, TxId, Zatoshis};

use crate::{AccountKind, ProposalRejectionKind};

/// Error returned by [`WalletStorage`](crate::WalletStorage) operations.
///
/// Canonical error type for every storage backend. Backends with a different native error
/// translate inside their impl rather than exposing an associated `Error` type on the
/// trait. Every variant carries an explicit [`FailurePosture`] so the wallet boundary does
/// not have to infer one from a `bool` or a stringified reason.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StorageError {
    /// The caller invoked an operation before [`crate::WalletStorage::open_or_create`].
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; call `open_or_create` first.
    #[error("wallet storage was not opened; call open_or_create first")]
    NotOpened,

    /// Another storage handle, in this process or another, already holds the wallet database
    /// at `db_path` open for writing.
    ///
    /// One storage handle writes a wallet database at a time; its clones share it. A second
    /// writer would keep its own per-key send lock and could swap the file under the first
    /// writer during a rebuild.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; stop the other writer, or share one
    /// handle by cloning it.
    #[error(
        "wallet database '{}' is already open for writing by another storage handle or process",
        db_path.display()
    )]
    DatabaseLocked {
        /// Path of the wallet database.
        db_path: std::path::PathBuf,
    },

    /// Schema migration failed.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; a schema mismatch needs manual
    /// intervention.
    #[error("wallet database migration failed: {reason}")]
    MigrationFailed {
        /// Underlying error description.
        reason: String,
    },

    /// A sqlite operation failed. The posture carries the inferred retry classification: a
    /// busy/locked database is `Retryable`; a missing table or invalid schema is
    /// `RequiresOperator`; a malformed query is `NotRetryable`.
    #[error("sqlite error ({posture:?}): {reason}")]
    SqliteFailed {
        /// Underlying error description.
        reason: String,
        /// Operator-facing posture for this failure.
        posture: FailurePosture,
    },

    /// The requested account was not found.
    ///
    /// Posture: [`FailurePosture::NotRetryable`].
    #[error("account not found in wallet")]
    AccountNotFound,

    /// An account already exists in this wallet.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; call
    /// [`crate::WalletStorage::find_account_for_seed`] or `Wallet::open` instead. Zally
    /// holds one account per wallet.
    #[error("an account already exists in this wallet; one account per wallet")]
    AccountAlreadyExists,

    /// A chain-tip pair violates the invariant that the settled tip cannot exceed the visible tip.
    #[error("invalid chain tips: settled tip {settled_tip} exceeds visible tip {visible_tip}")]
    InvalidChainTips {
        /// Highest source-visible block.
        visible_tip: BlockHeight,
        /// Highest source-settled block.
        settled_tip: BlockHeight,
    },

    /// A source-neutral wallet scan artifact cannot be represented by librustzcash.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]. The source returned a field outside the
    /// scanner protocol's representable range.
    #[error("wallet scan artifact field {field} is invalid: {reason}")]
    ScanArtifactInvalid {
        /// Stable field path within the scan artifact.
        field: &'static str,
        /// Diagnostic reason without sensitive wallet material.
        reason: String,
    },

    /// A background task panicked or was cancelled.
    ///
    /// Posture: [`FailurePosture::Retryable`]; the tokio runtime may accept the task on
    /// retry.
    #[error("blocking task panicked or was cancelled: {reason}")]
    BlockingTaskFailed {
        /// Underlying error description.
        reason: String,
    },

    /// Key derivation inside a storage operation failed.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; derivation is deterministic.
    #[error("key derivation failed: {reason}")]
    KeyDerivationFailed {
        /// Underlying error description.
        reason: String,
    },

    /// Sapling proving parameters are not available on disk.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; configure existing Sapling spend/output
    /// parameter paths through `SqliteOptions::with_sapling_proving_parameters`, or download
    /// them into the platform-default location (`~/.local/share/ZcashParams/` on macOS;
    /// `~/.zcash-params/` on Linux). The upstream `zcash_proofs::download_sapling_parameters`
    /// helper or the canonical `zcash-params` distribution bucket are the sources.
    #[error(
        "Sapling proving parameters are not available at the configured paths or the \
         platform-default location"
    )]
    ProverUnavailable,

    /// The requested shielded pool has no commitment-tree write path in this storage backend.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; upgrading to a release that adds the
    /// write path is the only way to record subtree roots for this pool.
    #[error("shielded pool {pool:?} has no subtree-root write path in this release")]
    ShieldedPoolUnsupported {
        /// The pool the caller requested.
        pool: zcash_protocol::ShieldedPool,
    },

    /// The supplied `IdempotencyKey` already maps to a different `TxId` in the ledger.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; the wallet layer surfaces the prior `TxId`
    /// to the caller instead of overwriting the ledger entry.
    #[error(
        "idempotency key already bound to a different transaction; \
         prior tx_id was recorded for this key"
    )]
    IdempotencyKeyConflict,

    /// A finalized PCZT is already stored for the transaction with different bytes.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; disclosure source material for an existing
    /// transaction identifier must never be replaced.
    #[error("transaction {tx_id} is already bound to different finalized PCZT bytes")]
    FinalizedPcztConflict {
        /// Transaction whose stored PCZT disagrees with the new bytes.
        tx_id: TxId,
    },

    /// A PCZT supplied for abandonment was not created by this wallet storage.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; only a Zally-created PCZT carries the
    /// owner token required to release its exact input locks.
    #[error("PCZT does not carry a Zally input-lock owner")]
    PcztLockOwnerMissing,

    /// A PCZT carries a malformed Zally input-lock owner.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; the proprietary field must contain one
    /// 32-byte librustzcash `LockOwner`.
    #[error("PCZT input-lock owner has invalid length {byte_count}; expected 32 bytes")]
    PcztLockOwnerMalformed {
        /// Number of bytes in the malformed proprietary field.
        byte_count: usize,
    },

    /// `scan_blocks` rejected the batch because the chain source served a block whose parent
    /// hash does not match the wallet's stored view at `at_height`.
    ///
    /// Posture: [`FailurePosture::Retryable`]. The wallet scans to the live chain tip, so a
    /// divergence at `at_height` is an ordinary reorg of the head. A reorg the chain source
    /// announced is rewound at its fork point before the next scan; one it did not announce
    /// reaches the sync driver's repair ladder, which rewinds below the orphan via
    /// `WalletStorage::revert_blocks_above` and re-runs sync. The rewind works at any depth.
    #[error(
        "chain reorg detected at height {at_height}; wallet must roll back to {} and re-sync",
        at_height.as_u32().saturating_sub(1)
    )]
    ChainReorgDetected {
        /// Height where the source's block history diverges from the wallet's view.
        at_height: BlockHeight,
    },

    /// The scanner computed a note-commitment subtree root that disagrees with a root
    /// already stored in the wallet tree: the wallet's derived chain state no longer
    /// matches the chain, and re-issuing the same scan fails deterministically until the
    /// stale tree state is discarded.
    ///
    /// Posture: [`FailurePosture::NotRetryable`] for the issuing call; the sync driver
    /// treats this as its cue to rewind deeper or rebuild derived state from the birthday.
    #[error("note commitment tree conflict: {reason}")]
    CommitmentTreeConflict {
        /// Underlying error description.
        reason: String,
    },

    /// The transparent output script could not be mapped to a wallet-supported transparent
    /// address kind.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; the chain source returned a malformed or
    /// unsupported transparent output.
    #[error("transparent output {tx_id:?}:{output_index} has an unsupported script")]
    TransparentOutputNotRecognized {
        /// Transaction that produced the unsupported output.
        tx_id: zally_core::TxId,
        /// Output index within the producing transaction.
        output_index: u32,
    },

    /// A transparent output reported a value that cannot be represented as Zcash zatoshis.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; the chain source returned an invalid value.
    #[error("transparent output value {value_zat} exceeds the zatoshis range")]
    TransparentOutputValueOutOfRange {
        /// Invalid value in zatoshis.
        value_zat: u64,
    },

    /// A persisted row carried an integer that does not fit the typed field it projects
    /// onto (e.g. a `u32` block height stored as an `i64` that overflowed, or a `Zatoshis`
    /// amount above `MAX_MONEY`).
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; corruption or a schema mismatch.
    #[error("persisted column '{column}' carried out-of-range raw {raw}")]
    RowValueOutOfRange {
        /// Column the offending value came from.
        column: &'static str,
        /// Stringified raw value for the operator.
        raw: String,
    },

    /// A dispense reservation would exceed the wallet's spendable balance.
    ///
    /// Posture: [`FailurePosture::NotRetryable`] until balance is replenished.
    #[error(
        "insufficient spendable balance: required {required_zat:?}, available {available_zat:?}"
    )]
    InsufficientFunds {
        /// Amount the reservation asked for.
        required_zat: Zatoshis,
        /// Spendable value left after the account's active reservations.
        available_zat: Zatoshis,
    },

    /// Every transparent address of one scope that the gap limit allows is in use, so the wallet
    /// cannot issue another yet.
    ///
    /// A payment is settled once it has 100 confirmations. Only a settled payment to an address
    /// issued after the last settled one frees room; one to an older address does not.
    /// Address issuance returns this for the `external` scope, and a ZIP 320 TEX payment for
    /// the `ephemeral` scope.
    ///
    /// Posture: [`FailurePosture::NotRetryable`] until such a payment settles. Raising that
    /// scope's [`zally_core::TransparentGapLimit`] or issuing a shielded address avoids the wait.
    #[error(
        "the {scope} transparent gap limit is reached at address index {next_index}; the wallet \
         can use another address once a payment to an address issued after the last settled \
         one has 100 confirmations"
    )]
    TransparentGapLimitReached {
        /// The [`zally_core::TransparentGapLimit`] field that is exhausted: `external`,
        /// `internal`, or `ephemeral`.
        scope: &'static str,
        /// Index of the first address the wallet could not issue.
        next_index: u32,
    },

    /// librustzcash refused to build a proposal or transaction.
    ///
    /// Posture follows [`ProposalRejectionKind::posture`].
    #[error("proposal rejected ({kind:?}): {reason}")]
    ProposalRejected {
        /// Why the proposal was rejected.
        kind: ProposalRejectionKind,
        /// Upstream error detail.
        reason: String,
    },

    /// Zally could not finish a proposal artifact librustzcash built, for example because
    /// the PCZT failed to serialize.
    ///
    /// Posture is carried explicitly so the wallet boundary does not have to infer it from
    /// the message string.
    #[error("proposal build failed ({posture:?}): {reason}")]
    ProposalBuildFailed {
        /// Underlying error description.
        reason: String,
        /// Operator-facing posture for this failure.
        posture: FailurePosture,
    },

    /// `release_hold` or `finalize_hold` was called for an
    /// identifier the storage layer has no row for.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; the caller already released, finalized,
    /// or never created this reservation.
    #[error("dispense reservation not found")]
    HoldNotFound,

    /// A `create_hold` call supplied a `request_id` already bound to another
    /// active reservation.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; the wallet boundary should look up the
    /// existing reservation by request id and surface it idempotently.
    #[error("dispense reservation request id is already bound to a prior reservation")]
    HoldRequestConflict,

    /// A guarded write's caller-supplied floor no longer holds: the wallet's
    /// `fully_scanned_height` has receded below `min_scanned_height` since the caller observed
    /// it, most likely because a reorg rewind landed between the caller's chain read and this
    /// write.
    ///
    /// Posture: [`FailurePosture::Restartable`]; the pinned view the caller read under has
    /// expired. Re-issuing the same write can never succeed; the caller re-observes the scan
    /// frontier under a fresh chain-epoch pin and restarts the operation from it.
    #[error(
        "scan frontier receded below {min_scanned_height}; observed {observed:?}, \
         a reorg rewind likely landed mid-write"
    )]
    ScanFrontierReceded {
        /// Scan frontier the caller observed before issuing the write.
        min_scanned_height: BlockHeight,
        /// Scan frontier observed at write time, `None` for a fully-reset wallet.
        observed: Option<BlockHeight>,
    },

    /// This storage backend does not implement `operation`.
    ///
    /// Returned by a [`crate::WalletStorage`] method added after the backend was written,
    /// whose default cannot answer from the backend's other methods.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; use a backend that implements the
    /// operation.
    #[error("wallet storage backend does not support {operation}")]
    OperationUnsupported {
        /// Name of the unsupported [`crate::WalletStorage`] method.
        operation: &'static str,
    },

    /// A continued transaction-history listing is pinned to a block the wallet no longer
    /// holds at `anchor_height`, or the wallet is no longer fully scanned through it: a
    /// reorg or a rebuild replaced history the earlier pages read.
    ///
    /// Posture: [`FailurePosture::Restartable`]; list again from the first page.
    #[error(
        "transaction history anchored at height {anchor_height} was reorganized; \
         list again from the first page"
    )]
    TransactionHistoryAnchorReorganized {
        /// Height of the block the listing was pinned to.
        anchor_height: BlockHeight,
    },

    /// The history position belongs to a different network.
    ///
    /// [`FailurePosture::NotRetryable`]. Use the position from this wallet's previous page.
    #[error("transaction history position belongs to a different network")]
    TransactionHistoryNetworkMismatch,

    /// No shielded note the account received matches the requested pool, output index, and
    /// mined height of `tx_id`.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]. A note named with another pool's index, another
    /// height, or another account never matches; list the account's receives again for the
    /// note as the wallet now records it.
    #[error("no shielded receive matches transaction {tx_id} in that pool, output, and height")]
    ShieldedReceiveNotFound {
        /// Transaction the caller named.
        tx_id: TxId,
    },

    /// The block the wallet holds at `mined_height` is not the block the caller confirmed holds
    /// `tx_id`, or the wallet holds no block there.
    ///
    /// Posture: [`FailurePosture::Restartable`]. A reorg replaced or rewound the block, in the
    /// chain source or in the wallet, possibly while the caller read the transaction. Nothing
    /// was written. Sync, list the account's receives again, and retry with the receive as the
    /// wallet now records it.
    #[error("the block at height {mined_height} holding transaction {tx_id} changed")]
    ShieldedReceiveBlockDiverged {
        /// Transaction of the receive.
        tx_id: TxId,
        /// Height the receive was recorded at.
        mined_height: BlockHeight,
    },

    /// The transaction bytes supplied for a shielded receive are not exactly `tx_id`, or the
    /// transaction they encode does not carry the receive's note.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]. The wallet's record of the receive
    /// contradicts the transaction, so the chain data it scanned or the bytes it was given are
    /// wrong. The receive's memo stays unretrieved.
    #[error("transaction {tx_id} does not back the shielded receive: {reason}")]
    ShieldedReceiveTransactionMismatch {
        /// Transaction of the receive.
        tx_id: TxId,
        /// What did not match.
        reason: String,
    },

    /// The note belongs to a different network.
    ///
    /// [`FailurePosture::NotRetryable`]. Use the network of the wallet that listed the note.
    #[error("shielded receive belongs to another network")]
    ShieldedReceiveNetworkMismatch,

    /// The wallet's account holds its keys differently from what the call needs, such as a
    /// seed opening an account imported from a UFVK.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; open the database with the authority
    /// it was created with, or give the other authority its own database.
    #[error("the wallet's account is {stored:?}, not {requested:?}")]
    AccountKindMismatch {
        /// How the stored account holds its keys.
        stored: AccountKind,
        /// How the caller expected it to.
        requested: AccountKind,
    },

    /// A key or artifact is for a network other than the one this storage was opened for.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; configuration mismatch.
    #[error("network mismatch: storage={storage:?}, requested={requested:?}")]
    NetworkMismatch {
        /// Network this storage was opened for.
        storage: Network,
        /// Network of the supplied key or artifact.
        requested: Network,
    },

    /// The scanned block or a note commitment root disagreed with the expected state.
    /// The transaction rolled back.
    ///
    /// Posture is [`FailurePosture::RequiresOperator`]. Check the source before retrying.
    #[error("scan disagrees with the verified state at height {height} in {field}: {reason}")]
    ScanStateMismatch {
        /// Height of the verified block.
        height: BlockHeight,
        /// Field of the expected tree state.
        field: &'static str,
        /// Diagnostic without wallet or transaction data.
        reason: String,
    },

    /// This storage backend cannot check a scan against a verified tree state, so it refused
    /// to scan rather than commit blocks unchecked.
    ///
    /// Returned by the default [`crate::WalletStorage::scan_blocks_to_state`].
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; use a backend that implements
    /// `scan_blocks_to_state`, such as `Sqlite`.
    #[error("this storage backend cannot check a scan against a verified tree state")]
    ScanToStateUnsupported,

    /// The wallet's verified birthday still awaits its checked first scan, so storage refused
    /// an operation that would scan or reset the wallet without that check.
    ///
    /// Returned by [`crate::WalletStorage::scan_blocks`],
    /// [`crate::WalletStorage::scan_blocks_to_tip`], and
    /// [`crate::WalletStorage::recreate_with_account`], and by a
    /// [`crate::WalletStorage::scan_blocks_to_state`] call that does not start at `birthday`.
    /// The refused call changed nothing.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; before ordinary sync, finish the
    /// birthday with [`crate::WalletStorage::scan_blocks_to_state`] starting at `birthday`
    /// from the verified prior block, or reset with
    /// [`crate::CheckedBirthdayStorage::recreate_with_verified_birthday`].
    #[error(
        "verified birthday at height {birthday} is pending: before ordinary sync, scan from \
         height {birthday} against a verified tree state to finish it"
    )]
    VerifiedBirthdayPending {
        /// Height of the pending verified birthday, the first block the wallet must scan.
        birthday: BlockHeight,
    },
}

impl StorageError {
    /// Operator-facing posture describing what the consumer may do.
    #[must_use]
    pub const fn posture(&self) -> FailurePosture {
        match self {
            Self::NotOpened
            | Self::ShieldedReceiveNetworkMismatch
            | Self::TransactionHistoryNetworkMismatch
            | Self::AccountNotFound
            | Self::AccountAlreadyExists
            | Self::InvalidChainTips { .. }
            | Self::ScanArtifactInvalid { .. }
            | Self::KeyDerivationFailed { .. }
            | Self::IdempotencyKeyConflict
            | Self::FinalizedPcztConflict { .. }
            | Self::PcztLockOwnerMissing
            | Self::PcztLockOwnerMalformed { .. }
            | Self::CommitmentTreeConflict { .. }
            | Self::TransparentOutputNotRecognized { .. }
            | Self::TransparentOutputValueOutOfRange { .. }
            | Self::InsufficientFunds { .. }
            | Self::TransparentGapLimitReached { .. }
            | Self::HoldNotFound
            | Self::HoldRequestConflict
            | Self::ShieldedReceiveNotFound { .. } => FailurePosture::NotRetryable,
            Self::MigrationFailed { .. }
            | Self::OperationUnsupported { .. }
            | Self::AccountKindMismatch { .. }
            | Self::NetworkMismatch { .. }
            | Self::DatabaseLocked { .. }
            | Self::ProverUnavailable
            | Self::ScanStateMismatch { .. }
            | Self::ScanToStateUnsupported
            | Self::VerifiedBirthdayPending { .. }
            | Self::ShieldedPoolUnsupported { .. }
            | Self::RowValueOutOfRange { .. }
            | Self::ShieldedReceiveTransactionMismatch { .. } => FailurePosture::RequiresOperator,
            Self::ChainReorgDetected { .. } | Self::BlockingTaskFailed { .. } => {
                FailurePosture::Retryable
            }
            Self::ScanFrontierReceded { .. }
            | Self::ShieldedReceiveBlockDiverged { .. }
            | Self::TransactionHistoryAnchorReorganized { .. } => FailurePosture::Restartable,
            Self::SqliteFailed { posture, .. } | Self::ProposalBuildFailed { posture, .. } => {
                *posture
            }
            Self::ProposalRejected { kind, .. } => kind.posture(),
        }
    }

    /// Convenience: `true` when the same call may succeed on retry.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        self.posture().allows_retry()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_error_posture_covers_every_variant() {
        let variants = [
            StorageError::NotOpened,
            StorageError::OperationUnsupported {
                operation: "get_account_ufvk",
            },
            StorageError::MigrationFailed { reason: "x".into() },
            StorageError::SqliteFailed {
                reason: "x".into(),
                posture: FailurePosture::Retryable,
            },
            StorageError::AccountNotFound,
            StorageError::AccountAlreadyExists,
            StorageError::AccountKindMismatch {
                stored: AccountKind::SeedDerived,
                requested: AccountKind::UfvkImported,
            },
            StorageError::NetworkMismatch {
                storage: Network::Mainnet,
                requested: Network::Testnet,
            },
            StorageError::ScanArtifactInvalid {
                field: "compact_transaction.fee_zat",
                reason: "x".into(),
            },
            StorageError::BlockingTaskFailed { reason: "x".into() },
            StorageError::KeyDerivationFailed { reason: "x".into() },
            StorageError::ProverUnavailable,
            StorageError::IdempotencyKeyConflict,
            StorageError::FinalizedPcztConflict {
                tx_id: TxId::from_bytes([0_u8; 32]),
            },
            StorageError::PcztLockOwnerMissing,
            StorageError::PcztLockOwnerMalformed { byte_count: 31 },
            StorageError::ChainReorgDetected {
                at_height: BlockHeight::from(1),
            },
            StorageError::CommitmentTreeConflict { reason: "x".into() },
            StorageError::TransparentOutputNotRecognized {
                tx_id: zally_core::TxId::from_bytes([0_u8; 32]),
                output_index: 0,
            },
            StorageError::TransparentOutputValueOutOfRange {
                value_zat: u64::MAX,
            },
            StorageError::RowValueOutOfRange {
                column: "x",
                raw: "y".to_owned(),
            },
            StorageError::InsufficientFunds {
                required_zat: Zatoshis::zero(),
                available_zat: Zatoshis::zero(),
            },
            StorageError::ProposalBuildFailed {
                reason: "x".into(),
                posture: FailurePosture::NotRetryable,
            },
            StorageError::ProposalRejected {
                kind: ProposalRejectionKind::InputsLocked,
                reason: "x".into(),
            },
            StorageError::HoldNotFound,
            StorageError::HoldRequestConflict,
            StorageError::ShieldedPoolUnsupported {
                pool: zcash_protocol::ShieldedPool::Ironwood,
            },
            StorageError::ScanFrontierReceded {
                min_scanned_height: BlockHeight::from(10),
                observed: Some(BlockHeight::from(5)),
            },
            StorageError::TransactionHistoryAnchorReorganized {
                anchor_height: BlockHeight::from(10),
            },
            StorageError::TransactionHistoryNetworkMismatch,
        ];
        for e in variants {
            let _ = e.posture();
            let _ = e.is_retryable();
        }
    }

    #[test]
    fn shielded_memo_errors_distinguish_new_requests_from_reorgs() {
        let tx_id = TxId::from_bytes([0; 32]);
        for error in [
            StorageError::ShieldedReceiveNetworkMismatch,
            StorageError::ShieldedReceiveNotFound { tx_id },
        ] {
            assert_eq!(error.posture(), FailurePosture::NotRetryable);
        }
        let diverged = StorageError::ShieldedReceiveBlockDiverged {
            tx_id,
            mined_height: BlockHeight::from(5),
        };
        assert_eq!(diverged.posture(), FailurePosture::Restartable);
        let mismatch = StorageError::ShieldedReceiveTransactionMismatch {
            tx_id,
            reason: "wrong transaction".into(),
        };
        assert_eq!(mismatch.posture(), FailurePosture::RequiresOperator);
    }

    #[test]
    fn sqlite_failed_posture_drives_classification() {
        let retryable = StorageError::SqliteFailed {
            reason: "lock contention".into(),
            posture: FailurePosture::Retryable,
        };
        assert!(retryable.is_retryable());
        let permanent = StorageError::SqliteFailed {
            reason: "no such table".into(),
            posture: FailurePosture::RequiresOperator,
        };
        assert!(!permanent.is_retryable());
    }

    #[test]
    fn verified_scan_errors_require_operator() {
        for error in [
            StorageError::ScanToStateUnsupported,
            StorageError::ScanStateMismatch {
                height: BlockHeight::from(1),
                field: "expected.block_hash",
                reason: "different block".to_owned(),
            },
        ] {
            assert_eq!(error.posture(), FailurePosture::RequiresOperator);
            assert!(!error.is_retryable());
        }
    }

    #[test]
    fn verified_birthday_pending_requires_operator_and_names_the_birthday() {
        let error = StorageError::VerifiedBirthdayPending {
            birthday: BlockHeight::from(4_009_900),
        };
        assert_eq!(error.posture(), FailurePosture::RequiresOperator);
        assert!(!error.is_retryable());
        assert!(error.to_string().contains("scan from height 4009900"));
    }

    #[test]
    fn scan_frontier_receded_is_restartable() {
        let error = StorageError::ScanFrontierReceded {
            min_scanned_height: BlockHeight::from(10),
            observed: Some(BlockHeight::from(5)),
        };
        assert_eq!(error.posture(), FailurePosture::Restartable);
        assert!(error.is_retryable());
    }
}
