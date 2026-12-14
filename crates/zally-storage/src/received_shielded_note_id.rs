//! Names one shielded note an account received.

use zally_core::{AccountId, BlockHeight, Network, TxId};

/// One shielded note an account received, with the height the wallet saw its transaction
/// mined at.
///
/// Sapling output indices and Orchard or Ironwood action indices are numbered separately, so
/// a note is named by its pool as well as its transaction and index. Storage answers for a
/// note only when every field matches a note the account received; the values come from a
/// listed receive, such as a [`crate::ReceivedShieldedNoteRow`], never from free input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ReceivedShieldedNoteId {
    /// Network of the wallet that received the note.
    pub network: Network,
    /// Account that received the note.
    pub account_id: AccountId,
    /// Pool the note lives on.
    pub protocol: zcash_protocol::ShieldedPool,
    /// Transaction that created the note.
    pub tx_id: TxId,
    /// Sapling output index, or Orchard or Ironwood action index, within the transaction.
    pub output_index: u32,
    /// Height at which the wallet saw the note's transaction mined.
    pub mined_height: BlockHeight,
}

impl ReceivedShieldedNoteId {
    /// Names the note `account_id` received in `protocol` at `output_index` of `tx_id`, mined
    /// at `mined_height`.
    #[must_use]
    #[allow(
        clippy::too_many_arguments,
        reason = "a note lookup checks all six independent coordinates against the stored receipt"
    )]
    pub const fn new(
        network: Network,
        account_id: AccountId,
        protocol: zcash_protocol::ShieldedPool,
        tx_id: TxId,
        output_index: u32,
        mined_height: BlockHeight,
    ) -> Self {
        Self {
            network,
            account_id,
            protocol,
            tx_id,
            output_index,
            mined_height,
        }
    }
}
