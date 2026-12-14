//! Transaction-history rows returned by
//! [`WalletStorage::list_transaction_history`](crate::WalletStorage::list_transaction_history).

use zally_core::{BlockHash, BlockHeight, TxId, Zatoshis};

use crate::ChainTips;

/// The scanned block a transaction-history listing is pinned to.
///
/// A first page pins the wallet's fully scanned block. Every later page of the same listing
/// checks that the wallet still holds this block at this height, so a reorg at or below it
/// fails the page instead of skipping or repeating rows.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TransactionHistoryAnchor {
    /// Height of the pinned block.
    pub height: BlockHeight,
    /// Hash of the pinned block.
    pub block_hash: BlockHash,
}

/// Position of the last row a page returned. The next page starts strictly after it in
/// newest-first order.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TransactionHistoryPosition {
    /// Mined height of the last returned row.
    pub mined_height: BlockHeight,
    /// Transaction of the last returned row.
    pub tx_id: TxId,
}

/// Where a continued transaction-history listing resumes.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TransactionHistoryContinuation {
    /// Block the listing was pinned to by its first page.
    pub anchor: TransactionHistoryAnchor,
    /// Last row the previous page returned.
    pub after: TransactionHistoryPosition,
}

/// One mined transaction that changed an account's balance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TransactionHistoryRow {
    /// The transaction.
    pub tx_id: TxId,
    /// Height of the block that mined it.
    pub mined_height: BlockHeight,
    /// Net change to the account's balance: value it received minus value it spent.
    pub delta_zat: i64,
    /// Fee the transaction paid, or `None` when the wallet does not know it.
    pub fee_zat: Option<Zatoshis>,
}

impl TransactionHistoryRow {
    /// Constructs a row.
    #[must_use]
    pub const fn new(
        tx_id: TxId,
        mined_height: BlockHeight,
        delta_zat: i64,
        fee_zat: Option<Zatoshis>,
    ) -> Self {
        Self {
            tx_id,
            mined_height,
            delta_zat,
            fee_zat,
        }
    }
}

/// One page of transaction-history rows, with the watermarks read in the same storage step.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TransactionHistoryListing {
    /// Rows, newest first: by mined height, then by transaction ID bytes, both descending.
    pub rows: Vec<TransactionHistoryRow>,
    /// Block the listing is pinned to, or `None` while the wallet has no fully scanned block.
    pub anchor: Option<TransactionHistoryAnchor>,
    /// Whether rows older than the last returned row exist below the anchor.
    pub has_more_rows: bool,
    /// Height through which every block from the wallet birthday is scanned.
    pub fully_scanned_height: Option<BlockHeight>,
    /// Chain tips the most recent sync recorded.
    pub chain_tips: Option<ChainTips>,
}

impl TransactionHistoryListing {
    /// Constructs a listing.
    #[must_use]
    pub const fn new(
        rows: Vec<TransactionHistoryRow>,
        anchor: Option<TransactionHistoryAnchor>,
        has_more_rows: bool,
        fully_scanned_height: Option<BlockHeight>,
        chain_tips: Option<ChainTips>,
    ) -> Self {
        Self {
            rows,
            anchor,
            has_more_rows,
            fully_scanned_height,
            chain_tips,
        }
    }
}
