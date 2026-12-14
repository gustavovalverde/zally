//! Paged, newest-first history of the mined transactions that changed an account's balance.

use zally_core::{AccountId, BlockHash, BlockHeight, Network, TxId};
use zally_storage::{
    TransactionHistoryAnchor, TransactionHistoryContinuation, TransactionHistoryEntry,
    TransactionHistoryListing, TransactionHistoryPosition,
};
use zcash_protocol::consensus::{NetworkType, Parameters as _};

use crate::error::WalletError;
use crate::wallet::Wallet;

/// What [`Wallet::list_transaction_history`] reads: the first page, or the page after a
/// cursor, holding at most a bounded number of entries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransactionHistoryRequest {
    max_entry_count: u32,
    after: Option<TransactionHistoryCursor>,
}

impl TransactionHistoryRequest {
    /// Largest page a request reads.
    pub const MAX_ENTRY_COUNT: u32 = 500;

    /// Requests the newest entries. `max_entry_count` is raised to 1 and lowered to
    /// [`Self::MAX_ENTRY_COUNT`] when outside that range.
    #[must_use]
    pub fn first_page(max_entry_count: u32) -> Self {
        Self {
            max_entry_count: max_entry_count.clamp(1, Self::MAX_ENTRY_COUNT),
            after: None,
        }
    }

    /// Requests the entries after `cursor`, the [`TransactionHistoryPage::next_cursor`] of the
    /// previous page. `max_entry_count` is bounded as in [`Self::first_page`].
    #[must_use]
    pub fn next_page(cursor: TransactionHistoryCursor, max_entry_count: u32) -> Self {
        Self {
            after: Some(cursor),
            ..Self::first_page(max_entry_count)
        }
    }

    /// Most entries the page holds.
    #[must_use]
    pub const fn max_entry_count(&self) -> u32 {
        self.max_entry_count
    }
}

/// One page of an account's transaction history, with the scan and settlement watermarks read
/// in the same storage step.
///
/// Entries run newest first: by mined height, then by transaction ID bytes, both descending,
/// so entries mined in one block keep a stable order across pages.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TransactionHistoryPage {
    /// Network the wallet is bound to.
    pub network: Network,
    /// Account the history belongs to.
    pub account_id: AccountId,
    /// Entries on this page, newest first.
    pub entries: Vec<TransactionHistoryEntry>,
    /// Cursor for the next page, or `None` when this page holds the oldest entry.
    pub next_cursor: Option<TransactionHistoryCursor>,
    /// Highest mined height this listing covers: the wallet's fully scanned height when the
    /// first page was read. `None` while the wallet has scanned nothing from its birthday.
    /// Transactions mined above it appear when a new listing starts from the first page.
    pub listed_through_height: Option<BlockHeight>,
    /// Height through which every block from the wallet birthday is scanned now.
    pub fully_scanned_height: Option<BlockHeight>,
    /// Settled tip the most recent sync recorded. An entry mined at or below it is beyond
    /// the chain source's reorg window.
    pub settled_tip_height: Option<BlockHeight>,
}

/// Opaque position in one account's transaction history, returned as
/// [`TransactionHistoryPage::next_cursor`].
///
/// The cursor names its network and account, the entry the page ended at, and the scanned
/// block the listing is pinned to. The next page fails with
/// [`WalletError::TransactionHistoryCursorStale`] once a reorg replaces that block, instead
/// of skipping or repeating entries. It holds no key material or amounts.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TransactionHistoryCursor {
    account_id_bytes: [u8; 16],
    continuation: TransactionHistoryContinuation,
}

const CURSOR_VERSION: u8 = 1;
const CURSOR_BYTE_COUNT: usize = 90;

impl TransactionHistoryCursor {
    /// Encodes the cursor for storage or transport.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let anchor = self.continuation.anchor;
        let after = self.continuation.after;
        let mut encoded = Vec::with_capacity(CURSOR_BYTE_COUNT);
        encoded.push(CURSOR_VERSION);
        encoded.push(network_code(after.network));
        encoded.extend_from_slice(&self.account_id_bytes);
        encoded.extend_from_slice(&anchor.height.as_u32().to_be_bytes());
        encoded.extend_from_slice(anchor.block_hash.as_bytes());
        encoded.extend_from_slice(&after.mined_height.as_u32().to_be_bytes());
        encoded.extend_from_slice(after.tx_id.as_bytes());
        encoded
    }

    /// Decodes a cursor produced by [`Self::to_bytes`].
    ///
    /// `not_retryable` with [`WalletError::TransactionHistoryCursorInvalid`] when the bytes
    /// are not a cursor this release encodes. A different network tag returns
    /// [`WalletError::TransactionHistoryCursorScopeMismatch`] (`not_retryable`).
    /// All Regtest schedules share one tag. The wallet also checks the anchor block.
    pub fn from_bytes(network: Network, encoded: &[u8]) -> Result<Self, WalletError> {
        let invalid = || WalletError::TransactionHistoryCursorInvalid;
        let encoded: &[u8; CURSOR_BYTE_COUNT] = encoded.try_into().map_err(|_| invalid())?;
        let [version, tag, rest @ ..] = encoded;
        if *version != CURSOR_VERSION || *tag > 2 {
            return Err(invalid());
        }
        if *tag != network_code(network) {
            return Err(WalletError::TransactionHistoryCursorScopeMismatch);
        }
        let (account_bytes, rest) = rest.split_first_chunk::<16>().ok_or_else(invalid)?;
        let (anchor_height, rest) = rest.split_first_chunk::<4>().ok_or_else(invalid)?;
        let (anchor_hash, rest) = rest.split_first_chunk::<32>().ok_or_else(invalid)?;
        let (after_height, rest) = rest.split_first_chunk::<4>().ok_or_else(invalid)?;
        let (after_tx_id, _) = rest.split_first_chunk::<32>().ok_or_else(invalid)?;
        let anchor = TransactionHistoryAnchor {
            height: BlockHeight::from(u32::from_be_bytes(*anchor_height)),
            block_hash: BlockHash::from_bytes(*anchor_hash),
        };
        let after = TransactionHistoryPosition {
            network,
            mined_height: BlockHeight::from(u32::from_be_bytes(*after_height)),
            tx_id: TxId::from_bytes(*after_tx_id),
        };
        if after.mined_height > anchor.height {
            return Err(invalid());
        }
        Ok(Self {
            account_id_bytes: *account_bytes,
            continuation: TransactionHistoryContinuation { anchor, after },
        })
    }
}

fn network_code(network: Network) -> u8 {
    match network.to_parameters().network_type() {
        NetworkType::Main => 0,
        NetworkType::Test => 1,
        NetworkType::Regtest => 2,
    }
}

impl Wallet {
    /// Lists mined activity observed for `account_id` up to its fully scanned block.
    ///
    /// The history excludes pending and reverted transactions. It can miss transparent
    /// activity, including outputs spent before discovery. Entries carry no memos,
    /// addresses, or raw transaction bytes.
    ///
    /// Call [`Wallet::sync`] for fresh history. Start with [`TransactionHistoryRequest::first_page`]
    /// and pass [`TransactionHistoryPage::next_cursor`] to [`TransactionHistoryRequest::next_page`]
    /// until it is `None`. The first page pins a block. Advancing the tip leaves the listing
    /// boundary unchanged. Restart from the first page to include newly discovered activity
    /// below that boundary.
    ///
    /// `restartable` with [`WalletError::TransactionHistoryCursorStale`] once a reorg or a
    /// rebuild replaced the listing's pinned block: list again from the first page.
    /// `not_retryable` with [`WalletError::TransactionHistoryCursorScopeMismatch`] for a
    /// cursor from another account or network. `requires_operator` on unknown account;
    /// `retryable` on transient storage I/O.
    pub async fn list_transaction_history(
        &self,
        account_id: AccountId,
        request: TransactionHistoryRequest,
    ) -> Result<TransactionHistoryPage, WalletError> {
        let network = self.inner.network;
        let continuation = match request.after {
            Some(cursor) => {
                if cursor.continuation.after.network != network
                    || cursor.account_id_bytes != *account_id.as_uuid().as_bytes()
                {
                    return Err(WalletError::TransactionHistoryCursorScopeMismatch);
                }
                Some(cursor.continuation)
            }
            None => None,
        };
        let listing = self
            .inner
            .storage
            .list_transaction_history(account_id, continuation, request.max_entry_count)
            .await
            .map_err(WalletError::from)?;
        if let Some(entry) = listing.rows.iter().find(|row| row.network != network) {
            return Err(WalletError::NetworkMismatch {
                storage: entry.network,
                requested: network,
            });
        }
        Ok(history_page(network, account_id, listing))
    }
}

fn history_page(
    network: Network,
    account_id: AccountId,
    listing: TransactionHistoryListing,
) -> TransactionHistoryPage {
    let next_cursor = listing
        .anchor
        .zip(listing.rows.last())
        .filter(|_| listing.has_more_rows)
        .map(|(anchor, last)| TransactionHistoryCursor {
            account_id_bytes: *account_id.as_uuid().as_bytes(),
            continuation: TransactionHistoryContinuation {
                anchor,
                after: TransactionHistoryPosition {
                    network,
                    mined_height: last.mined_height,
                    tx_id: last.tx_id,
                },
            },
        });
    TransactionHistoryPage {
        network,
        account_id,
        entries: listing.rows,
        next_cursor,
        listed_through_height: listing.anchor.map(|anchor| anchor.height),
        fully_scanned_height: listing.fully_scanned_height,
        settled_tip_height: listing.chain_tips.map(|tips| tips.settled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor() -> TransactionHistoryCursor {
        TransactionHistoryCursor {
            account_id_bytes: [7; 16],
            continuation: TransactionHistoryContinuation {
                anchor: TransactionHistoryAnchor {
                    height: BlockHeight::from(120),
                    block_hash: BlockHash::from_bytes([9; 32]),
                },
                after: TransactionHistoryPosition {
                    network: Network::Testnet,
                    mined_height: BlockHeight::from(110),
                    tx_id: TxId::from_bytes([3; 32]),
                },
            },
        }
    }

    #[test]
    fn cursor_round_trips_through_bytes() -> Result<(), WalletError> {
        let original = cursor();
        assert_eq!(
            TransactionHistoryCursor::from_bytes(Network::Testnet, &original.to_bytes())?,
            original
        );
        Ok(())
    }

    #[test]
    fn a_cursor_from_another_network_is_refused() {
        assert!(matches!(
            TransactionHistoryCursor::from_bytes(Network::Mainnet, &cursor().to_bytes()),
            Err(WalletError::TransactionHistoryCursorScopeMismatch)
        ));
    }

    #[test]
    fn malformed_cursor_bytes_are_refused() {
        let encoded = cursor().to_bytes();
        let truncated = &encoded[..encoded.len() - 1];
        let mut unknown_version = encoded.clone();
        unknown_version[0] = 2;
        let mut unknown_network = encoded.clone();
        unknown_network[1] = 3;
        let mut position_above_anchor = encoded.clone();
        position_above_anchor[54..58].copy_from_slice(&121_u32.to_be_bytes());
        for refused in [
            truncated,
            &unknown_version,
            &unknown_network,
            &position_above_anchor,
        ] {
            assert!(matches!(
                TransactionHistoryCursor::from_bytes(Network::Testnet, refused),
                Err(WalletError::TransactionHistoryCursorInvalid)
            ));
        }
    }

    #[test]
    fn page_size_is_bounded() {
        assert_eq!(
            TransactionHistoryRequest::first_page(0).max_entry_count(),
            1
        );
        assert_eq!(
            TransactionHistoryRequest::next_page(cursor(), u32::MAX).max_entry_count(),
            TransactionHistoryRequest::MAX_ENTRY_COUNT
        );
    }
}
