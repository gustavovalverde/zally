//! `MempoolSource` trait and the mempool read vocabulary.

use std::fmt;
use std::num::NonZeroU32;
use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
use zally_core::{BlockHeight, Network, TxId};

use crate::error::ChainSourceError;
use crate::source::{BlockId, ChainEpoch, ChainSource};

/// Optional read plane for the transactions a chain source's node holds unmined.
///
/// A consumer learns the mempool in two steps. It reads every page of one snapshot walk,
/// starting from [`MempoolSnapshotRequest::first_page`] and following
/// [`MempoolSnapshotPage::next_page_request`]. It then subscribes to
/// [`Self::mempool_event_envelopes`] from the last page's
/// [`MempoolSnapshotPage::event_stream_start`]. Together, the walk and the events after its
/// start describe every transaction the source holds. A change made during the walk can
/// appear in both, so consumers apply events idempotently.
///
/// When the source no longer retains a cursor, the call fails with
/// [`ChainSourceError::MempoolCursorExpired`]. The consumer then discards the walk and the
/// event cursor and reads a fresh snapshot.
///
/// The mempool is advisory. [`MempoolEvent::Mined`] reports what the source observed; the
/// canonical chain read through [`ChainSource`] stays the authority on whether, and where, a
/// transaction is mined.
///
/// A [`ChainSource`] does not have to implement this trait.
#[async_trait]
pub trait MempoolSource: ChainSource {
    /// Reads one bounded page of a mempool snapshot walk.
    ///
    /// A page carries at most [`MempoolSnapshotRequest::max_entry_count`] transactions, and the
    /// source may return fewer. Every page of one walk carries the same event stream start.
    ///
    /// Retry posture: the call does not retry. After a
    /// [`Restartable`](crate::FailurePosture::Restartable) error, including
    /// [`ChainSourceError::MempoolCursorExpired`], restart the walk from its first page. After a
    /// [`Retryable`](crate::FailurePosture::Retryable) error, retry the same request with
    /// backoff.
    async fn mempool_snapshot(
        &self,
        request: MempoolSnapshotRequest,
    ) -> Result<MempoolSnapshotPage, ChainSourceError>;

    /// Subscribes to mempool events from an explicit `start`.
    ///
    /// A source can end a subscription normally to bound its cursor history. At end of
    /// stream or after a [`Retryable`](crate::FailurePosture::Retryable) error, subscribe again
    /// after the last applied cursor, or reuse `start` if no event was applied.
    /// The stream ends after its first error. After
    /// [`ChainSourceError::MempoolCursorExpired`] or [`ChainSourceError::MempoolCursorInvalid`],
    /// read a fresh snapshot and subscribe from its start instead. Do the same when resuming
    /// after a cursor keeps failing: Zinder reports an unrecognized event cursor as a
    /// `Retryable` error.
    async fn mempool_event_envelopes(
        &self,
        start: MempoolEventStreamStart,
    ) -> Result<MempoolEventEnvelopeStream, ChainSourceError>;
}

/// One page request of a mempool snapshot walk.
///
/// A walk starts with [`Self::first_page`] and continues with the request each page returns
/// from [`MempoolSnapshotPage::next_page_request`]. A continuation carries the source's opaque
/// page cursor; its `Debug` output omits it.
#[derive(Clone, Eq, PartialEq)]
pub struct MempoolSnapshotRequest {
    max_entry_count: NonZeroU32,
    continuation: Option<SnapshotContinuation>,
}

#[derive(Clone, Eq, PartialEq)]
struct SnapshotContinuation {
    network: Network,
    page_cursor_bytes: Vec<u8>,
    events_resume_cursor: Option<MempoolEventCursor>,
}

impl MempoolSnapshotRequest {
    /// Requests the first page of a new walk, with at most `max_entry_count` transactions.
    #[must_use]
    pub const fn first_page(max_entry_count: NonZeroU32) -> Self {
        Self {
            max_entry_count,
            continuation: None,
        }
    }

    /// Returns the most transactions a page may carry.
    #[must_use]
    pub const fn max_entry_count(&self) -> NonZeroU32 {
        self.max_entry_count
    }

    /// Returns the network that issued this continuation, or `None` on a first page.
    #[must_use]
    pub fn network(&self) -> Option<Network> {
        self.continuation
            .as_ref()
            .map(|continuation| continuation.network)
    }

    /// Returns the source's opaque page cursor, or `None` for the first page of a walk.
    #[must_use]
    pub fn page_cursor_bytes(&self) -> Option<&[u8]> {
        self.continuation
            .as_ref()
            .map(|continuation| continuation.page_cursor_bytes.as_slice())
    }
}

impl fmt::Debug for MempoolSnapshotRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MempoolSnapshotRequest")
            .field("max_entry_count", &self.max_entry_count)
            .field("is_first_page", &self.continuation.is_none())
            .finish_non_exhaustive()
    }
}

/// One bounded page of a mempool snapshot walk.
#[derive(Clone, Eq, PartialEq)]
pub struct MempoolSnapshotPage {
    chain_epoch: ChainEpoch,
    snapshot_age_ms: u64,
    events_resume_cursor: Option<MempoolEventCursor>,
    transactions: Vec<MempoolTransaction>,
    max_entry_count: NonZeroU32,
    next_page_cursor_bytes: Option<Vec<u8>>,
}

impl MempoolSnapshotPage {
    /// Builds the page a source read for `request`.
    ///
    /// `chain_epoch` is the epoch the source served the page at; the source certified its mempool
    /// view under that epoch's visible tip. `snapshot_age_ms` is the time since that
    /// certification. `events_resume_cursor` is the event cursor the walk began at, or `None`
    /// when the source had applied no mempool event yet. `next_page_cursor_bytes` is the
    /// source's opaque cursor for the next page, or `None` on the last page.
    ///
    /// # Errors
    ///
    /// Returns [`ChainSourceError::MalformedMempoolSnapshot`] when the page carries more
    /// transactions than `request` allows, when a continued walk's events resume cursor differs
    /// from the one the walk began at, or when a page claims to continue without
    /// transactions or an advancing cursor. [`ChainSourceError::NetworkMismatch`]
    /// means a transaction or continued page disagrees with the walk's network.
    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is a separate field of the source's page, validated together"
    )]
    pub fn new(
        request: &MempoolSnapshotRequest,
        chain_epoch: ChainEpoch,
        snapshot_age_ms: u64,
        events_resume_cursor: Option<MempoolEventCursor>,
        transactions: Vec<MempoolTransaction>,
        next_page_cursor_bytes: Option<Vec<u8>>,
    ) -> Result<Self, ChainSourceError> {
        let max_entry_count = request.max_entry_count;
        if transactions.len() > usize::try_from(max_entry_count.get()).unwrap_or(usize::MAX) {
            return Err(ChainSourceError::MalformedMempoolSnapshot {
                reason: format!(
                    "page carries {} transactions, above the requested {max_entry_count}",
                    transactions.len()
                ),
            });
        }
        for requested_network in [
            request.network(),
            events_resume_cursor
                .as_ref()
                .map(MempoolEventCursor::network),
        ]
        .into_iter()
        .flatten()
        {
            if requested_network != chain_epoch.network() {
                return Err(ChainSourceError::NetworkMismatch {
                    chain_source_network: chain_epoch.network(),
                    requested_network,
                });
            }
        }
        if let Some(continuation) = &request.continuation
            && continuation.events_resume_cursor != events_resume_cursor
        {
            return Err(ChainSourceError::MalformedMempoolSnapshot {
                reason: "events resume cursor changed within one snapshot walk".to_owned(),
            });
        }
        if let Some(next) = &next_page_cursor_bytes
            && (next.is_empty() || Some(next.as_slice()) == request.page_cursor_bytes())
        {
            return Err(ChainSourceError::MalformedMempoolSnapshot {
                reason: "next page cursor is empty or did not advance".to_owned(),
            });
        }
        if next_page_cursor_bytes.is_some() && transactions.is_empty() {
            return Err(ChainSourceError::MalformedMempoolSnapshot {
                reason: "a page followed by another page carries no transactions".to_owned(),
            });
        }
        if let Some(transaction) = transactions
            .iter()
            .find(|transaction| transaction.network != chain_epoch.network())
        {
            return Err(ChainSourceError::NetworkMismatch {
                chain_source_network: chain_epoch.network(),
                requested_network: transaction.network,
            });
        }
        Ok(Self {
            chain_epoch,
            snapshot_age_ms,
            events_resume_cursor,
            transactions,
            max_entry_count,
            next_page_cursor_bytes,
        })
    }

    /// Returns the epoch the source served this page at. The source certified its mempool view
    /// under this epoch's visible tip.
    #[must_use]
    pub const fn chain_epoch(&self) -> ChainEpoch {
        self.chain_epoch
    }

    /// Returns the milliseconds between the source certifying its mempool view and serving this
    /// page.
    #[must_use]
    pub const fn snapshot_age_ms(&self) -> u64 {
        self.snapshot_age_ms
    }

    /// Returns the transactions on this page.
    #[must_use]
    pub fn transactions(&self) -> &[MempoolTransaction] {
        &self.transactions
    }

    /// Returns the request for the next page of this walk, or `None` when this page is the last.
    #[must_use]
    pub fn next_page_request(&self) -> Option<MempoolSnapshotRequest> {
        self.next_page_cursor_bytes
            .as_ref()
            .map(|page_cursor_bytes| MempoolSnapshotRequest {
                max_entry_count: self.max_entry_count,
                continuation: Some(SnapshotContinuation {
                    network: self.chain_epoch.network(),
                    page_cursor_bytes: page_cursor_bytes.clone(),
                    events_resume_cursor: self.events_resume_cursor.clone(),
                }),
            })
    }

    /// Returns where to subscribe to mempool events once every page of the walk is read.
    ///
    /// The start is the same on every page of one walk: after the event the walk began at, or
    /// the earliest retained event when the source had applied none.
    #[must_use]
    pub fn event_stream_start(&self) -> MempoolEventStreamStart {
        self.events_resume_cursor.clone().map_or(
            MempoolEventStreamStart::EarliestRetained,
            MempoolEventStreamStart::AfterCursor,
        )
    }
}

impl fmt::Debug for MempoolSnapshotPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MempoolSnapshotPage")
            .field("chain_epoch", &self.chain_epoch)
            .field("snapshot_age_ms", &self.snapshot_age_ms)
            .field("transactions", &self.transactions)
            .field("has_next_page", &self.next_page_cursor_bytes.is_some())
            .finish_non_exhaustive()
    }
}

/// A transaction the source observed in its node's mempool.
///
/// The source reports `tx_id` alongside the serialized bytes; this type does not parse them.
/// A consumer that parses the bytes, for example to trial-decrypt them, checks the parsed
/// transaction's ID against `tx_id` before relating mempool events to it. `Debug` output omits
/// the bytes.
#[derive(Clone, Eq, PartialEq)]
pub struct MempoolTransaction {
    network: Network,
    tx_id: TxId,
    raw_tx_bytes: Vec<u8>,
    observed_at_height: BlockHeight,
}

impl MempoolTransaction {
    /// Builds a mempool transaction a source observed on `network` while its visible tip was at
    /// `observed_at_height`.
    #[must_use]
    pub const fn new(
        network: Network,
        tx_id: TxId,
        raw_tx_bytes: Vec<u8>,
        observed_at_height: BlockHeight,
    ) -> Self {
        Self {
            network,
            tx_id,
            raw_tx_bytes,
            observed_at_height,
        }
    }

    /// Returns the network the source observed the transaction on.
    #[must_use]
    pub const fn network(&self) -> Network {
        self.network
    }

    /// Returns the source-reported transaction ID.
    #[must_use]
    pub const fn tx_id(&self) -> TxId {
        self.tx_id
    }

    /// Returns the serialized transaction.
    #[must_use]
    pub fn raw_tx_bytes(&self) -> &[u8] {
        &self.raw_tx_bytes
    }

    /// Returns the source's visible tip height when it first observed the transaction.
    ///
    /// Trial decryption of an unmined transaction takes this as the chain tip height.
    #[must_use]
    pub const fn observed_at_height(&self) -> BlockHeight {
        self.observed_at_height
    }
}

impl fmt::Debug for MempoolTransaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MempoolTransaction")
            .field("network", &self.network)
            .field("tx_id", &self.tx_id)
            .field("observed_at_height", &self.observed_at_height)
            .finish_non_exhaustive()
    }
}

/// Opaque cursor for resuming a mempool-event stream.
///
/// Mempool-event cursors are independent of [`crate::ChainEventCursor`]. `Debug` output omits
/// the cursor bytes.
#[derive(Clone, Eq, Hash, PartialEq)]
pub struct MempoolEventCursor {
    network: Network,
    cursor_bytes: Vec<u8>,
}

impl MempoolEventCursor {
    /// Creates a cursor from bytes returned by a mempool source.
    #[must_use]
    pub fn from_bytes(network: Network, cursor_bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            network,
            cursor_bytes: cursor_bytes.into(),
        }
    }

    /// Returns the network that issued the cursor.
    #[must_use]
    pub const fn network(&self) -> Network {
        self.network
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

impl fmt::Debug for MempoolEventCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MempoolEventCursor")
            .field("network", &self.network)
            .finish_non_exhaustive()
    }
}

/// Explicit start position for a mempool-event subscription.
///
/// A snapshot walk names its start through [`MempoolSnapshotPage::event_stream_start`]. A
/// reconnect resumes after the cursor of the last applied event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MempoolEventStreamStart {
    /// Resume strictly after this cursor.
    AfterCursor(MempoolEventCursor),
    /// Replay from the source's earliest retained mempool event.
    EarliestRetained,
}

/// Cursor-bound mempool event.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct MempoolEventEnvelope {
    /// Cursor for resuming strictly after this event.
    pub cursor: MempoolEventCursor,
    /// Monotonic sequence in the mempool-event stream, independent of chain-event sequences.
    pub event_sequence: u64,
    /// Mempool change the source observed.
    pub event: MempoolEvent,
}

impl MempoolEventEnvelope {
    /// Constructs a cursor-bound mempool event.
    #[must_use]
    pub const fn new(cursor: MempoolEventCursor, event_sequence: u64, event: MempoolEvent) -> Self {
        Self {
            cursor,
            event_sequence,
            event,
        }
    }
}

/// Mempool change a source observed.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum MempoolEvent {
    /// The transaction entered the mempool. A transaction a reorg returned to the mempool is
    /// added again.
    Added {
        /// The observed transaction.
        transaction: MempoolTransaction,
    },
    /// The source removed the transaction from its mempool observation. An unknown
    /// removal reason can also precede confirmation by the canonical scan.
    Invalidated {
        /// Network on which the source observed this transaction.
        network: Network,
        /// Transaction that left the mempool.
        tx_id: TxId,
        /// Why the source's node removed it.
        reason: MempoolEvictionReason,
    },
    /// The source observed the transaction mined. The canonical chain stays the authority:
    /// a reorg can return the transaction to the mempool.
    Mined {
        /// Network on which the source observed this transaction.
        network: Network,
        /// Mined transaction.
        tx_id: TxId,
        /// Block the source observed mining it.
        mined_block: BlockId,
    },
}

impl MempoolEvent {
    /// Network on which the source observed the event.
    #[must_use]
    pub const fn network(&self) -> Network {
        match self {
            Self::Added { transaction } => transaction.network(),
            Self::Mined { network, .. } | Self::Invalidated { network, .. } => *network,
        }
    }
}

/// The source's explanation for a transaction leaving its mempool.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum MempoolEvictionReason {
    /// A transaction spending the same inputs was admitted instead.
    Conflict,
    /// The node's mempool expiry policy removed it.
    Expired,
    /// The node's fee policy removed it.
    LowFee,
    /// The node's consensus or policy checks rejected it.
    NodeRejected,
    /// The source did not classify the removal, or classified it in a way this build does
    /// not know.
    Unknown,
}

/// Stream of cursor-bound mempool events.
pub type MempoolEventEnvelopeStream =
    Pin<Box<dyn Stream<Item = Result<MempoolEventEnvelope, ChainSourceError>> + Send>>;
