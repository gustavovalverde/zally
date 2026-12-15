//! `ChainSource` trait and the supporting domain vocabulary.

use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
use zally_core::{
    BlockHash, BlockHeight, CompactBlockArtifact, Network, TreeStateArtifact, TxId, Zatoshis,
};

use crate::error::ChainSourceError;
use crate::transaction::{TransactionParseError, check_exact_transaction};

/// Inclusive block-height range.
///
/// Constructors validate `start_height <= end_height` so iteration order is unambiguous.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BlockHeightRange {
    /// First block in the range (inclusive).
    start_height: BlockHeight,
    /// Last block in the range (inclusive).
    end_height: BlockHeight,
}

/// Source-neutral identity for one immutable chain epoch.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChainEpochId(u64);

impl ChainEpochId {
    /// Constructs a chain-epoch identity from the source's monotonic value.
    #[must_use]
    pub const fn new(epoch_value: u64) -> Self {
        Self(epoch_value)
    }

    /// Returns the source-provided monotonic value.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }
}

/// Canonical block identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BlockId {
    /// Block height.
    pub height: BlockHeight,
    /// Consensus block hash in Zally's canonical byte order.
    pub hash: BlockHash,
}

/// One source-authenticated immutable chain epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChainEpoch {
    id: ChainEpochId,
    network: Network,
    visible_tip: BlockId,
    settled_tip: BlockId,
}

impl ChainEpoch {
    /// Constructs an epoch when its settled tip does not exceed its visible tip.
    #[must_use]
    pub fn new(
        id: ChainEpochId,
        network: Network,
        visible_tip: BlockId,
        settled_tip: BlockId,
    ) -> Option<Self> {
        if settled_tip.height.as_u32() > visible_tip.height.as_u32()
            || (settled_tip.height.as_u32() == visible_tip.height.as_u32()
                && settled_tip.hash.as_bytes() != visible_tip.hash.as_bytes())
        {
            None
        } else {
            Some(Self {
                id,
                network,
                visible_tip,
                settled_tip,
            })
        }
    }

    /// Returns the immutable source epoch identity.
    #[must_use]
    pub const fn id(self) -> ChainEpochId {
        self.id
    }

    /// Returns the network authenticated by this epoch.
    #[must_use]
    pub const fn network(self) -> Network {
        self.network
    }

    /// Returns the epoch's visible tip.
    #[must_use]
    pub const fn visible_tip(self) -> BlockId {
        self.visible_tip
    }

    /// Returns the epoch's settled tip.
    #[must_use]
    pub const fn settled_tip(self) -> BlockId {
        self.settled_tip
    }
}

impl BlockHeightRange {
    /// Constructs a range. Returns `None` if `start_height > end_height`.
    #[must_use]
    pub fn new(start_height: BlockHeight, end_height: BlockHeight) -> Option<Self> {
        if start_height.as_u32() > end_height.as_u32() {
            None
        } else {
            Some(Self {
                start_height,
                end_height,
            })
        }
    }

    /// Number of blocks in the range (inclusive on both ends).
    #[must_use]
    pub fn block_count(&self) -> u64 {
        u64::from(self.end_height.as_u32()) - u64::from(self.start_height.as_u32()) + 1
    }

    /// Returns the first block in the range.
    #[must_use]
    pub const fn start_height(self) -> BlockHeight {
        self.start_height
    }

    /// Returns the last block in the range.
    #[must_use]
    pub const fn end_height(self) -> BlockHeight {
        self.end_height
    }
}

/// Shielded pool selector. Zally's vocabulary for `zcash_protocol::ShieldedPool`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum ShieldedPool {
    /// Sapling pool.
    Sapling,
    /// Orchard pool.
    Orchard,
    /// Ironwood pool.
    Ironwood,
}

/// Index of a subtree root in a pool's note commitment tree.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SubtreeIndex(pub u32);

/// A subtree root for a shielded pool's note commitment tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SubtreeRoot {
    /// Index of this subtree root in the pool's tree.
    pub index: SubtreeIndex,
    /// 32-byte digest of the subtree's root.
    pub root_bytes: [u8; 32],
    /// Height of the block that completed this subtree. `put_*_subtree_roots`
    /// records it as the shard checkpoint, so a wallet can witness notes in the
    /// subtree without scanning every block it spans.
    pub completing_block_height: BlockHeight,
}

/// A spendable transparent UTXO at the source's current tip.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TransparentUtxo {
    /// Transaction that produced this output.
    pub tx_id: TxId,
    /// Output index within the producing transaction.
    pub output_index: u32,
    /// Value in zatoshis.
    pub value_zat: Zatoshis,
    /// Block height at which the output was mined.
    pub confirmed_at_height: BlockHeight,
    /// Output `scriptPubKey` bytes.
    pub script_pub_key_bytes: Vec<u8>,
}

/// Status of a transaction at the source's current view.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum TransactionStatus {
    /// Transaction is mined at `confirmed_at_height`.
    Confirmed {
        /// Transaction identifier.
        tx_id: TxId,
        /// Height at which the transaction was mined.
        confirmed_at_height: BlockHeight,
    },
    /// Transaction is in the mempool but not yet mined.
    InMempool {
        /// Transaction identifier.
        tx_id: TxId,
    },
    /// Transaction is unknown to the source.
    NotFound,
}

/// A transaction in a canonical block, with its exact serialized bytes.
///
/// [`MinedTransaction::new`] refuses bytes that are not exactly the serialization of the
/// transaction they are offered as, so every value carries the transaction its `tx_id` names.
/// `Debug` reports the size of the bytes, not the bytes.
#[derive(Clone, Eq, PartialEq)]
pub struct MinedTransaction {
    network: Network,
    tx_id: TxId,
    block: BlockId,
    raw_tx_bytes: Vec<u8>,
}

impl MinedTransaction {
    /// Pairs `raw_tx_bytes` with the canonical `block` that holds transaction `tx_id`.
    ///
    /// # Errors
    ///
    /// Returns [`TransactionParseError`] when the bytes do not parse, continue past the end
    /// of the transaction, or encode a transaction other than `tx_id`.
    pub fn new(
        network: Network,
        tx_id: TxId,
        block: BlockId,
        raw_tx_bytes: Vec<u8>,
    ) -> Result<Self, TransactionParseError> {
        check_exact_transaction(&raw_tx_bytes, tx_id)?;
        Ok(Self {
            network,
            tx_id,
            block,
            raw_tx_bytes,
        })
    }

    /// The network of the canonical block containing this transaction.
    #[must_use]
    pub const fn network(&self) -> Network {
        self.network
    }

    /// Returns the transaction's identifier.
    #[must_use]
    pub const fn tx_id(&self) -> TxId {
        self.tx_id
    }

    /// Returns the canonical block that holds the transaction.
    #[must_use]
    pub const fn block(&self) -> BlockId {
        self.block
    }

    /// Returns the transaction's serialized bytes.
    #[must_use]
    pub fn raw_tx_bytes(&self) -> &[u8] {
        &self.raw_tx_bytes
    }

    /// Consumes the value and returns the transaction's serialized bytes.
    #[must_use]
    pub fn into_raw_tx_bytes(self) -> Vec<u8> {
        self.raw_tx_bytes
    }
}

impl std::fmt::Debug for MinedTransaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MinedTransaction")
            .field("network", &self.network)
            .field("tx_id", &self.tx_id)
            .field("block", &self.block)
            .field("raw_tx_byte_count", &self.raw_tx_bytes.len())
            .finish()
    }
}

/// Chain-event variant the source emits.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum ChainEvent {
    /// A non-reorg commit advanced the visible chain or its settled prefix.
    ChainCommitted {
        /// Source-authenticated committed epoch and exact range.
        committed: ChainEpochCommitted,
    },
    /// Reorg detected: reverted blocks were replaced.
    ChainReorged {
        /// Source-authenticated epoch and range that were invalidated.
        reverted: ChainRangeReverted,
        /// Source-authenticated replacement epoch and range.
        committed: ChainEpochCommitted,
    },
}

/// Durable range committed by one chain event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChainEpochCommitted {
    /// Chain epoch visible after the commit.
    pub chain_epoch: ChainEpoch,
    /// Inclusive block range included in the commit.
    pub block_range: BlockHeightRange,
}

/// Previously visible range invalidated by a reorg.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChainRangeReverted {
    /// Chain epoch that contained the reverted range.
    pub chain_epoch: ChainEpoch,
    /// Inclusive block range invalidated by the transition.
    pub block_range: BlockHeightRange,
}

/// Opaque cursor for resuming a chain-event stream.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChainEventCursor {
    cursor_bytes: Vec<u8>,
}

impl ChainEventCursor {
    /// Creates a cursor from bytes returned by a chain source.
    #[must_use]
    pub fn from_bytes(cursor_bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            cursor_bytes: cursor_bytes.into(),
        }
    }

    /// Returns the opaque cursor bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.cursor_bytes
    }

    /// Consumes the cursor and returns the opaque bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.cursor_bytes
    }
}

/// Explicit start position for a chain-event subscription.
///
/// A subscriber states its intent rather than overloading an absent cursor.
/// [`Self::AfterCursor`] resumes strictly after a durably applied cursor: the
/// reconnect path once at least one event has been delivered.
/// [`Self::EarliestRetained`] replays the source's retained window from its
/// floor: the bootstrap path for a subscription that holds no cursor yet.
/// [`Self::LiveTail`] resolves once at subscribe time to the current stream
/// head and delivers only events applied afterwards.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ChainEventStreamStart {
    /// Resume strictly after this cursor.
    AfterCursor(ChainEventCursor),
    /// Replay from the source's earliest retained event.
    EarliestRetained,
    /// Start at the stream head resolved at subscribe time.
    LiveTail,
}

/// Safe recovery position for an expired chain-event cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum ChainEventCursorRecovery {
    /// Discard the expired cursor and replay from the source retention floor.
    EarliestRetained,
}

/// Cursor-bound chain event returned to wallet consumers.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub struct ChainEventEnvelope {
    /// Cursor for resuming strictly after this event.
    pub cursor: ChainEventCursor,
    /// Monotonic sequence in this event stream.
    pub event_sequence: u64,
    /// Full source-authenticated chain epoch visible after this event.
    pub chain_epoch: ChainEpoch,
    /// Source-neutral chain transition.
    pub event: ChainEvent,
}

impl ChainEventEnvelope {
    /// Constructs a cursor-bound chain event.
    #[must_use]
    pub const fn new(
        cursor: ChainEventCursor,
        event_sequence: u64,
        chain_epoch: ChainEpoch,
        event: ChainEvent,
    ) -> Self {
        Self {
            cursor,
            event_sequence,
            chain_epoch,
            event,
        }
    }
}

/// Stream of compact blocks. Each item is exactly one block.
pub type CompactBlockStream =
    Pin<Box<dyn Stream<Item = Result<CompactBlockArtifact, ChainSourceError>> + Send>>;

/// Stream of cursor-bound chain events.
pub type ChainEventEnvelopeStream =
    Pin<Box<dyn Stream<Item = Result<ChainEventEnvelope, ChainSourceError>> + Send>>;

/// A compact range and both of its proven boundary states under one epoch.
/// The source determines whether the block fields are also authenticated.
pub struct AnchoredScan {
    /// State immediately before the range.
    pub prior: TreeStateArtifact,
    /// Consecutive blocks in ascending order.
    pub blocks: CompactBlockStream,
    /// State the wallet must match before it commits the scan.
    pub end: TreeStateArtifact,
}

pub(crate) async fn read_anchored_scan(
    source: &(impl ChainSource + ?Sized),
    chain_epoch: ChainEpoch,
    range: BlockHeightRange,
) -> Result<AnchoredScan, ChainSourceError> {
    let Some(anchor) = source.history_anchor() else {
        return Err(ChainSourceError::UnsupportedResponse {
            response: "an anchored scan requires a trusted block",
        });
    };
    if range.end_height() >= anchor.height {
        return Err(ChainSourceError::HistoryAnchorNotAbove {
            block_height: range.end_height(),
            anchor_height: anchor.height,
        });
    }
    let prior_height = BlockHeight::from(range.start_height().as_u32().saturating_sub(1));
    let (prior, end) = source
        .scan_boundary_states(chain_epoch, prior_height, range.end_height())
        .await?;
    let blocks = source.compact_blocks(chain_epoch, range).await?;
    Ok(AnchoredScan { prior, blocks, end })
}

/// Chain-read plane.
///
/// Testkit consumers use `zally_testkit::MockChainSource`. A `ZinderChainSource`
/// implementation is available behind the `zinder` cargo feature. Implementations route
/// blocking work through `tokio::task::spawn_blocking` and emit Zally-vocabulary errors.
#[async_trait]
pub trait ChainSource: Send + Sync + 'static {
    /// Network this chain source is bound to.
    fn network(&self) -> Network;

    /// Returns the caller's trusted block when every tree state from this
    /// source must be proven under it. A scan must finish below that block
    /// and match the proven end state before committing.
    fn history_anchor(&self) -> Option<BlockId> {
        None
    }

    /// Acquires one immutable chain epoch. Every artifact read in a sync attempt receives
    /// this value so visible and settled tips cannot drift across source epochs.
    async fn current_epoch(&self) -> Result<ChainEpoch, ChainSourceError>;

    /// Streams compact blocks in `block_range` (inclusive on both ends).
    async fn compact_blocks(
        &self,
        chain_epoch: ChainEpoch,
        block_range: BlockHeightRange,
    ) -> Result<CompactBlockStream, ChainSourceError>;

    /// Returns the canonical tree state at `block_height`.
    async fn tree_state_at(
        &self,
        chain_epoch: ChainEpoch,
        block_height: BlockHeight,
    ) -> Result<TreeStateArtifact, ChainSourceError>;

    /// Returns the tree states at `prior_height` and `end_height`, in that order: the
    /// state a scan chunk starts from and the state it must end at.
    ///
    /// A wallet reads both boundaries through this call only from a source with a
    /// [history anchor](Self::history_anchor), so the source can prove them together. The
    /// default reads each distinct height once through [`Self::tree_state_at`] under
    /// `chain_epoch`. Equal heights return the same state twice.
    async fn scan_boundary_states(
        &self,
        chain_epoch: ChainEpoch,
        prior_height: BlockHeight,
        end_height: BlockHeight,
    ) -> Result<(TreeStateArtifact, TreeStateArtifact), ChainSourceError> {
        if prior_height == end_height {
            let state = self.tree_state_at(chain_epoch, prior_height).await?;
            return Ok((state.clone(), state));
        }
        let prior = self.tree_state_at(chain_epoch, prior_height).await?;
        let end = self.tree_state_at(chain_epoch, end_height).await?;
        Ok((prior, end))
    }

    /// Fetches both proven boundary states and the blocks between them.
    /// A source with authenticated scans must reject missing or invalid evidence
    /// before it yields a block. Other anchored sources check boundaries only.
    async fn anchored_scan(
        &self,
        chain_epoch: ChainEpoch,
        range: BlockHeightRange,
    ) -> Result<AnchoredScan, ChainSourceError> {
        read_anchored_scan(self, chain_epoch, range).await
    }

    /// Returns subtree roots for `pool` starting at `start_index`.
    async fn subtree_roots(
        &self,
        chain_epoch: ChainEpoch,
        pool: ShieldedPool,
        start_index: SubtreeIndex,
        max_count: u32,
    ) -> Result<Vec<SubtreeRoot>, ChainSourceError>;

    /// Looks up a transaction in the canonical chain visible at `chain_epoch`.
    ///
    /// The wallet frees an idempotency key for a payment it judges unmineable only after this
    /// returns [`TransactionStatus::NotFound`], so `NotFound` must mean that the transaction is
    /// absent from every block of the canonical chain the epoch makes visible. A source that
    /// cannot promise that, because the epoch expired, the history the transaction could sit in
    /// is unavailable, or the lookup failed for any other reason, must return an error instead:
    /// an error leaves the payment unjudged, while a wrong `NotFound` lets its key pay twice. A
    /// source that missed the transaction but cannot prove the absence returns
    /// [`ChainSourceError::TransactionAbsenceUnprovable`].
    async fn transaction_status(
        &self,
        chain_epoch: ChainEpoch,
        tx_id: TxId,
    ) -> Result<TransactionStatus, ChainSourceError>;

    /// Returns transaction `tx_id` with its serialized bytes and the canonical block that holds
    /// it, or `None` when no canonical block the epoch makes visible holds it, including while
    /// it waits in the mempool.
    ///
    /// Asking for a transaction tells the source which transaction the wallet cares about, so
    /// the wallet reads one only when its caller asks for it; sync never does. A source that
    /// holds the transaction mined but keeps no bytes for it returns
    /// [`ChainSourceError::TransactionBytesUnavailable`], and one whose bytes are not exactly
    /// the transaction's serialization returns [`ChainSourceError::MalformedTransaction`]. An
    /// absence the source cannot prove is an error, as for [`Self::transaction_status`].
    ///
    /// The default implementation returns [`ChainSourceError::OperationUnsupported`]. The
    /// wallet does not retry this read; the error's posture tells the caller whether to.
    async fn mined_transaction(
        &self,
        chain_epoch: ChainEpoch,
        tx_id: TxId,
    ) -> Result<Option<MinedTransaction>, ChainSourceError> {
        let _ = (chain_epoch, tx_id);
        Err(ChainSourceError::OperationUnsupported {
            operation: "mined_transaction",
        })
    }

    /// Returns the complete unspent set for a transparent address at one chain epoch.
    ///
    /// Takes the address as raw `scriptPubKey` bytes so implementations stay free of any
    /// particular address-encoding crate.
    async fn transparent_utxos(
        &self,
        chain_epoch: ChainEpoch,
        script_pub_key_bytes: &[u8],
    ) -> Result<Vec<TransparentUtxo>, ChainSourceError>;

    /// Subscribes to cursor-bound chain events from an explicit `start`.
    async fn chain_event_envelopes(
        &self,
        start: ChainEventStreamStart,
    ) -> Result<ChainEventEnvelopeStream, ChainSourceError>;

    /// Returns the depth, in blocks, of the deepest reorg the source follows, as the source
    /// is configured now.
    ///
    /// The source never replaces a block more than this far below its visible tip: it halts
    /// rather than follow a deeper reorg. A wallet's settled verdicts, and its promise never
    /// to pay twice, hold only while this is at least the deepest reorg the node can produce
    /// (1,000 blocks for Zebra).
    async fn reorg_window_blocks(&self) -> Result<u32, ChainSourceError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_id(height: u32, hash_byte: u8) -> BlockId {
        BlockId {
            height: BlockHeight::from(height),
            hash: BlockHash::from_bytes([hash_byte; 32]),
        }
    }

    #[test]
    fn chain_epoch_enforces_tip_order_and_same_height_identity() {
        let id = ChainEpochId::new(7);
        let network = Network::regtest();
        assert!(ChainEpoch::new(id, network, block_id(10, 1), block_id(9, 2)).is_some());
        assert!(ChainEpoch::new(id, network, block_id(10, 1), block_id(10, 1)).is_some());
        assert!(ChainEpoch::new(id, network, block_id(9, 1), block_id(10, 1)).is_none());
        assert!(ChainEpoch::new(id, network, block_id(10, 1), block_id(10, 2)).is_none());
    }

    #[test]
    fn block_height_range_counts_the_full_u32_domain() {
        let Some(range) = BlockHeightRange::new(BlockHeight::from(0), BlockHeight::from(u32::MAX))
        else {
            unreachable!("the full block-height domain is ordered")
        };
        assert_eq!(range.block_count(), u64::from(u32::MAX) + 1);
    }
}
