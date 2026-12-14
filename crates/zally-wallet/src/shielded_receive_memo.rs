//! Memos of shielded receives: a storage-only read and an explicit full-transaction lookup.

use std::future::Future;

use zally_chain::{BlockId, ChainSource, ChainSourceError, TransactionParseError};
use zally_core::{AccountId, Memo, MemoBytes};
use zally_storage::ReceivedShieldedNoteId;

use crate::error::WalletError;
use crate::received_note::ShieldedReceiveRecord;
use crate::spend::protocol_shielded_pool;
use crate::wallet::Wallet;

/// What the wallet holds of the memo of one shielded receive.
///
/// `Debug` names the variant and never prints memo contents.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum ShieldedReceiveMemo {
    /// The wallet holds no memo for the receive. Compact blocks carry no memos, so a receive
    /// found by scanning has none until [`Wallet::sync_shielded_receive_memo`] retrieves its
    /// transaction.
    NotRetrieved,
    /// The sender attached no memo: ZIP 302's empty memo, `0xF6` followed by zeros.
    Empty,
    /// A ZIP 302 text memo, decoded as UTF-8 without its trailing zeros.
    Text(String),
    /// A memo that is not text: arbitrary data, a format ZIP 302 reserves, or a text-tagged
    /// memo that is not valid UTF-8. Carries the 512 memo bytes; never render them as text.
    Opaque(MemoBytes),
}

impl ShieldedReceiveMemo {
    fn from_memo_bytes(memo_bytes: MemoBytes) -> Self {
        match Memo::try_from(&memo_bytes) {
            Ok(Memo::Empty) => Self::Empty,
            Ok(Memo::Text(text)) => Self::Text(text.to_string()),
            Ok(Memo::Future(_) | Memo::Arbitrary(_)) | Err(_) => Self::Opaque(memo_bytes),
        }
    }
}

impl std::fmt::Debug for ShieldedReceiveMemo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotRetrieved => "NotRetrieved",
            Self::Empty => "Empty",
            Self::Text(_) => "Text(..)",
            Self::Opaque(_) => "Opaque(..)",
        })
    }
}

impl Wallet {
    /// Returns the memo the wallet holds for `receive`, one of `account_id`'s receives from
    /// [`Wallet::list_shielded_receives`].
    ///
    /// Reads storage only and tells no chain source anything. A receive found by scanning
    /// compact blocks reports [`ShieldedReceiveMemo::NotRetrieved`] until
    /// [`Wallet::sync_shielded_receive_memo`] retrieves its transaction; the retrieved memo
    /// persists across restarts. The receive names its pool, so unlike
    /// [`Wallet::read_text_memo`] the answer never comes from a note in another pool.
    ///
    /// # Errors
    ///
    /// - [`WalletError::ShieldedReceiveNotFound`] (`not_retryable`) unless `account_id`
    ///   received a note in the receive's pool at its output index and mined height.
    /// - [`WalletError::AccountNotFound`] (`requires_operator`) for an unknown account.
    /// - [`WalletError::Storage`] (`retryable`) on transient storage I/O.
    pub async fn get_shielded_receive_memo(
        &self,
        account_id: AccountId,
        receive: &ShieldedReceiveRecord,
    ) -> Result<ShieldedReceiveMemo, WalletError> {
        let note = received_note_id(self.network(), account_id, receive)?;
        let memo_bytes = self.inner.storage.find_shielded_receive_memo(note).await?;
        Ok(memo_bytes.map_or(
            ShieldedReceiveMemo::NotRetrieved,
            ShieldedReceiveMemo::from_memo_bytes,
        ))
    }

    /// Returns the memo of `receive`, retrieving its full transaction from `chain` when the
    /// wallet holds no memo for it yet, and stores the memo for later reads.
    ///
    /// The lookup asks `chain` for the receive's transaction by its ID, which tells the
    /// source's operator that this wallet cares about that transaction. The wallet never asks
    /// on its own: [`Wallet::sync`], [`crate::SyncDriver`], and every storage read leave memos
    /// unretrieved. Call this only for the receives whose memos the caller needs, through a
    /// source trusted with that link. A receive whose memo the wallet already holds answers
    /// from storage without contacting `chain`.
    ///
    /// The source must hold the transaction in the block the wallet recorded for the receive,
    /// at the same height and with the block hash the wallet holds, and its bytes must be
    /// exactly that transaction. The wallet decrypts it with its own viewing keys and stores it
    /// as a transaction it received, never as one it sent: it enters no broadcast, idempotency,
    /// or hold ledger. The write rechecks the receive and its block in the same storage step,
    /// so a reorg rewind that lands during the lookup stores nothing. Each chain read waits at
    /// most [`crate::WalletOptions::source_lookup_timeout_ms`]; the call does not retry.
    ///
    /// # Errors
    ///
    /// - [`WalletError::NetworkMismatch`] (`requires_operator`) when `chain` or its epoch
    ///   serves another network.
    /// - [`WalletError::ShieldedReceiveNotFound`] (`not_retryable`) unless `account_id`
    ///   received a note in the receive's pool at its output index and mined height.
    /// - [`WalletError::ShieldedReceiveBlockDiverged`] (`restartable`) when the source does not
    ///   hold the transaction in the block the wallet recorded, or the wallet's block changed
    ///   during the lookup. Nothing is stored; sync, list the receives again, and retry.
    /// - [`WalletError::ChainSource`] with [`ChainSourceError::TransactionBytesUnavailable`]
    ///   (`requires_operator`) when the source keeps no bytes for mined transactions;
    ///   [`ChainSourceError::OperationUnsupported`] (`requires_operator`) when the source does
    ///   not serve full transactions; [`ChainSourceError::MalformedTransaction`]
    ///   (`requires_operator`) when its bytes are not the transaction; and
    ///   [`ChainSourceError::Unavailable`] (`retryable`) when a read outlasts the timeout.
    ///   Other chain-source errors keep their own posture.
    /// - [`WalletError::AccountNotFound`] (`requires_operator`) for an unknown account, and
    ///   [`WalletError::Storage`] for a storage failure, with its posture.
    pub async fn sync_shielded_receive_memo(
        &self,
        account_id: AccountId,
        receive: &ShieldedReceiveRecord,
        chain: &dyn ChainSource,
    ) -> Result<ShieldedReceiveMemo, WalletError> {
        if chain.network() != self.network() {
            return Err(WalletError::NetworkMismatch {
                storage: self.network(),
                requested: chain.network(),
            });
        }
        let note = received_note_id(self.network(), account_id, receive)?;
        let storage = &self.inner.storage;
        if let Some(memo_bytes) = storage.find_shielded_receive_memo(note).await? {
            return Ok(ShieldedReceiveMemo::from_memo_bytes(memo_bytes));
        }
        let tx_id = receive.tx_id;
        let diverged = || WalletError::ShieldedReceiveBlockDiverged {
            tx_id,
            mined_height: receive.mined_height,
        };
        let held_block = BlockId {
            height: receive.mined_height,
            hash: storage
                .find_scanned_block_hash(receive.mined_height)
                .await?
                .ok_or_else(diverged)?,
        };
        let epoch = self.read_chain_in_time(chain.current_epoch()).await?;
        if epoch.network() != self.network() {
            return Err(WalletError::NetworkMismatch {
                storage: self.network(),
                requested: epoch.network(),
            });
        }
        let mined = self
            .read_chain_in_time(chain.mined_transaction(epoch, tx_id))
            .await?
            .ok_or_else(diverged)?;
        if mined.network() != self.network() {
            return Err(WalletError::NetworkMismatch {
                storage: self.network(),
                requested: mined.network(),
            });
        }
        if mined.tx_id() != tx_id {
            return Err(ChainSourceError::MalformedTransaction {
                tx_id,
                source: TransactionParseError::TransactionIdMismatch {
                    expected_tx_id: tx_id,
                    parsed_tx_id: mined.tx_id(),
                },
            }
            .into());
        }
        if mined.block() != held_block {
            return Err(diverged());
        }
        let memo_bytes = storage
            .record_shielded_receive_transaction(note, held_block.hash, mined.into_raw_tx_bytes())
            .await?;
        Ok(ShieldedReceiveMemo::from_memo_bytes(memo_bytes))
    }

    async fn read_chain_in_time<T>(
        &self,
        read: impl Future<Output = Result<T, ChainSourceError>>,
    ) -> Result<T, WalletError> {
        tokio::time::timeout(self.source_lookup_timeout(), read)
            .await
            .map_err(|_elapsed| ChainSourceError::Unavailable {
                reason: "the chain source did not answer within source_lookup_timeout_ms"
                    .to_owned(),
            })?
            .map_err(WalletError::from)
    }
}

fn received_note_id(
    network: zally_core::Network,
    account_id: AccountId,
    receive: &ShieldedReceiveRecord,
) -> Result<ReceivedShieldedNoteId, WalletError> {
    Ok(ReceivedShieldedNoteId::new(
        network,
        account_id,
        protocol_shielded_pool(receive.pool)?,
        receive.tx_id,
        receive.output_index,
        receive.mined_height,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_memo_contents() {
        let text = ShieldedReceiveMemo::Text("invoice 4417".to_owned());
        assert_eq!(format!("{text:?}"), "Text(..)");
        let opaque = ShieldedReceiveMemo::Opaque(MemoBytes::empty());
        assert_eq!(format!("{opaque:?}"), "Opaque(..)");
    }

    #[test]
    fn memo_bytes_classify_by_zip_302() {
        assert_eq!(
            ShieldedReceiveMemo::from_memo_bytes(MemoBytes::empty()),
            ShieldedReceiveMemo::Empty
        );
        let text = MemoBytes::from_bytes(b"thanks").unwrap_or_else(|_| MemoBytes::empty());
        assert_eq!(
            ShieldedReceiveMemo::from_memo_bytes(text),
            ShieldedReceiveMemo::Text("thanks".to_owned())
        );
        let mut arbitrary = [0_u8; 512];
        arbitrary[0] = 0xFF;
        arbitrary[1] = 0x01;
        let arbitrary = MemoBytes::from_bytes(&arbitrary).unwrap_or_else(|_| MemoBytes::empty());
        assert!(matches!(
            ShieldedReceiveMemo::from_memo_bytes(arbitrary),
            ShieldedReceiveMemo::Opaque(_)
        ));
        let invalid_utf8 =
            MemoBytes::from_bytes(&[0xC3, 0x28]).unwrap_or_else(|_| MemoBytes::empty());
        assert!(matches!(
            ShieldedReceiveMemo::from_memo_bytes(invalid_utf8),
            ShieldedReceiveMemo::Opaque(_)
        ));
    }
}
