//! Scripted mempool behind [`MockChainSource`]'s [`MempoolSource`] implementation.
//!
//! A test drives the mempool through [`MockChainSourceHandle`]: it adds, invalidates, and mines
//! transactions, each change recorded as a retained mempool event. A snapshot walk freezes the
//! mempool and its event position at the first page and serves the rest of the walk from that
//! copy. The handle can also expire event cursors or snapshot walks, interrupt live event
//! streams, queue read failures, and report what the consumer asked for.

use std::collections::HashMap;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use zally_chain::{
    BlockId, ChainEpoch, ChainSourceError, MempoolEvent, MempoolEventCursor, MempoolEventEnvelope,
    MempoolEventEnvelopeStream, MempoolEventStreamStart, MempoolEvictionReason,
    MempoolSnapshotPage, MempoolSnapshotRequest, MempoolSource, MempoolTransaction,
};
use zally_core::{Network, TxId};

use crate::mock_chain_source::{MockChainSource, MockChainSourceHandle};

const MEMPOOL_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Mempool contents, retained events, and scripted behavior shared by a mock and its handles.
pub(crate) struct MockMempool {
    network: Network,
    transactions: Vec<MempoolTransaction>,
    retained_events: Vec<MempoolEventEnvelope>,
    next_event_sequence: u64,
    retained_from_sequence: u64,
    walks: HashMap<u64, FrozenWalk>,
    next_walk_id: u64,
    snapshot_failures: Vec<ChainSourceError>,
    subscription_failures: Vec<ChainSourceError>,
    snapshot_requests: Vec<MempoolSnapshotRequest>,
    subscription_starts: Vec<MempoolEventStreamStart>,
    live_tx: broadcast::Sender<LiveDelivery>,
}

struct FrozenWalk {
    transactions: Vec<MempoolTransaction>,
    events_resume_cursor: Option<MempoolEventCursor>,
}

#[derive(Clone)]
enum LiveDelivery {
    Event(Box<MempoolEventEnvelope>),
    Close,
    Interrupt,
}

impl MockMempool {
    pub(crate) fn new(network: Network) -> Self {
        let (live_tx, _receiver) = broadcast::channel(MEMPOOL_EVENT_CHANNEL_CAPACITY);
        Self {
            network,
            transactions: Vec::new(),
            retained_events: Vec::new(),
            next_event_sequence: 1,
            retained_from_sequence: 1,
            walks: HashMap::new(),
            next_walk_id: 1,
            snapshot_failures: Vec::new(),
            subscription_failures: Vec::new(),
            snapshot_requests: Vec::new(),
            subscription_starts: Vec::new(),
            live_tx,
        }
    }

    fn record(&mut self, event: MempoolEvent) {
        let sequence = self.next_event_sequence;
        self.next_event_sequence = sequence.saturating_add(1);
        let envelope =
            MempoolEventEnvelope::new(event_cursor(self.network, sequence), sequence, event);
        self.retained_events.push(envelope.clone());
        let _ = self.live_tx.send(LiveDelivery::Event(Box::new(envelope)));
    }

    fn latest_event_sequence(&self) -> u64 {
        self.next_event_sequence.saturating_sub(1)
    }

    fn remove(&mut self, tx_id: TxId) {
        self.transactions
            .retain(|transaction| transaction.tx_id() != tx_id);
    }

    fn snapshot_page(
        &mut self,
        request: &MempoolSnapshotRequest,
        chain_epoch: ChainEpoch,
    ) -> Result<MempoolSnapshotPage, ChainSourceError> {
        if let Some(requested_network) = request.network()
            && requested_network != self.network
        {
            return Err(ChainSourceError::NetworkMismatch {
                chain_source_network: self.network,
                requested_network,
            });
        }
        self.snapshot_requests.push(request.clone());
        if !self.snapshot_failures.is_empty() {
            return Err(self.snapshot_failures.remove(0));
        }
        let (walk_id, offset) = match request.page_cursor_bytes() {
            None => {
                let walk_id = self.next_walk_id;
                self.next_walk_id = walk_id.saturating_add(1);
                let latest = self.latest_event_sequence();
                self.walks.insert(
                    walk_id,
                    FrozenWalk {
                        transactions: self.transactions.clone(),
                        events_resume_cursor: (latest > 0)
                            .then(|| event_cursor(self.network, latest)),
                    },
                );
                (walk_id, 0)
            }
            Some(cursor_bytes) => {
                parse_page_cursor(cursor_bytes).ok_or(ChainSourceError::MempoolCursorInvalid)?
            }
        };
        let walk = self
            .walks
            .get(&walk_id)
            .ok_or(ChainSourceError::MempoolCursorExpired)?;
        let page_end = offset
            .saturating_add(usize::try_from(request.max_entry_count().get()).unwrap_or(usize::MAX))
            .min(walk.transactions.len());
        let transactions = walk
            .transactions
            .get(offset..page_end)
            .unwrap_or_default()
            .to_vec();
        let events_resume_cursor = walk.events_resume_cursor.clone();
        let next_page_cursor_bytes =
            (page_end < walk.transactions.len()).then(|| page_cursor(walk_id, page_end));
        if next_page_cursor_bytes.is_none() {
            self.walks.remove(&walk_id);
        }
        MempoolSnapshotPage::new(
            request,
            chain_epoch,
            0,
            events_resume_cursor,
            transactions,
            next_page_cursor_bytes,
        )
    }

    fn subscribe(
        &mut self,
        start: &MempoolEventStreamStart,
    ) -> Result<MempoolEventEnvelopeStream, ChainSourceError> {
        self.subscription_starts.push(start.clone());
        if !self.subscription_failures.is_empty() {
            return Err(self.subscription_failures.remove(0));
        }
        let latest = self.latest_event_sequence();
        let resume_after_sequence = match start {
            MempoolEventStreamStart::AfterCursor(cursor) => {
                if cursor.network() != self.network {
                    return Err(ChainSourceError::NetworkMismatch {
                        chain_source_network: self.network,
                        requested_network: cursor.network(),
                    });
                }
                let sequence = cursor_sequence(cursor)
                    .filter(|sequence| *sequence <= latest)
                    .ok_or(ChainSourceError::MempoolCursorInvalid)?;
                if sequence.saturating_add(1) < self.retained_from_sequence {
                    return Err(ChainSourceError::MempoolCursorExpired);
                }
                sequence
            }
            MempoolEventStreamStart::EarliestRetained => {
                self.retained_from_sequence.saturating_sub(1)
            }
        };
        let replay: Vec<Result<MempoolEventEnvelope, ChainSourceError>> = self
            .retained_events
            .iter()
            .filter(|envelope| envelope.event_sequence > resume_after_sequence)
            .cloned()
            .map(Ok)
            .collect();
        let live = futures_util::stream::unfold(
            Some(self.live_tx.subscribe()),
            move |receiver| async move {
                let mut receiver = receiver?;
                loop {
                    match receiver.recv().await {
                        Ok(LiveDelivery::Event(envelope)) if envelope.event_sequence > latest => {
                            return Some((Ok(*envelope), Some(receiver)));
                        }
                        Ok(LiveDelivery::Event(_)) => {}
                        Ok(LiveDelivery::Interrupt) | Err(RecvError::Lagged(_)) => {
                            let interruption = ChainSourceError::Unavailable {
                                reason: "the mock interrupted the mempool event stream".to_owned(),
                            };
                            return Some((Err(interruption), None));
                        }
                        Ok(LiveDelivery::Close) | Err(RecvError::Closed) => return None,
                    }
                }
            },
        );
        Ok(Box::pin(futures_util::StreamExt::chain(
            futures_util::stream::iter(replay),
            live,
        )))
    }
}

impl MockChainSourceHandle {
    /// Adds `transaction` to the mempool, replacing one with the same ID, and records
    /// [`MempoolEvent::Added`]. Adding a transaction again replays its event.
    pub fn add_mempool_transaction(&self, transaction: MempoolTransaction) {
        let mut mempool = self.mempool().lock();
        mempool.remove(transaction.tx_id());
        mempool.transactions.push(transaction.clone());
        mempool.record(MempoolEvent::Added { transaction });
    }

    /// Removes `tx_id` from the mempool and records [`MempoolEvent::Invalidated`].
    pub fn invalidate_mempool_transaction(&self, tx_id: TxId, reason: MempoolEvictionReason) {
        let mut mempool = self.mempool().lock();
        mempool.remove(tx_id);
        let network = mempool.network;
        mempool.record(MempoolEvent::Invalidated {
            network,
            tx_id,
            reason,
        });
    }

    /// Removes `tx_id` from the mempool and records [`MempoolEvent::Mined`] in `mined_block`.
    /// The canonical chain the mock serves is unchanged.
    pub fn mine_mempool_transaction(&self, tx_id: TxId, mined_block: BlockId) {
        let mut mempool = self.mempool().lock();
        mempool.remove(tx_id);
        let network = mempool.network;
        mempool.record(MempoolEvent::Mined {
            network,
            tx_id,
            mined_block,
        });
    }

    /// Sequence of the most recent mempool event, `0` before the first.
    #[must_use]
    pub fn latest_mempool_event_sequence(&self) -> u64 {
        self.mempool().lock().latest_event_sequence()
    }

    /// Drops every retained mempool event up to and including `sequence`, so a cursor before
    /// it resumes with [`ChainSourceError::MempoolCursorExpired`].
    pub fn expire_mempool_events_through(&self, sequence: u64) {
        let mut mempool = self.mempool().lock();
        mempool.retained_from_sequence = sequence.saturating_add(1);
        let floor = mempool.retained_from_sequence;
        mempool
            .retained_events
            .retain(|envelope| envelope.event_sequence >= floor);
    }

    /// Forgets every snapshot walk in progress, so its next page fails with
    /// [`ChainSourceError::MempoolCursorExpired`].
    pub fn expire_mempool_snapshot_walks(&self) {
        self.mempool().lock().walks.clear();
    }

    /// Closes active subscriptions at a clean boundary, as Zinder does at its stream limit.
    pub fn close_mempool_events(&self) {
        let _ = self.mempool().lock().live_tx.send(LiveDelivery::Close);
    }

    /// Ends every open mempool event stream with a retryable
    /// [`ChainSourceError::Unavailable`].
    pub fn interrupt_mempool_events(&self) {
        let _ = self.mempool().lock().live_tx.send(LiveDelivery::Interrupt);
    }

    /// Queues `count` failures for the next snapshot page reads, in order.
    pub fn fail_mempool_snapshots_next(
        &self,
        count: u32,
        mut produce_error: impl FnMut() -> ChainSourceError,
    ) {
        let mut mempool = self.mempool().lock();
        for _ in 0..count {
            mempool.snapshot_failures.push(produce_error());
        }
    }

    /// Queues `count` failures for the next mempool event subscriptions, in order.
    pub fn fail_mempool_subscriptions_next(
        &self,
        count: u32,
        mut produce_error: impl FnMut() -> ChainSourceError,
    ) {
        let mut mempool = self.mempool().lock();
        for _ in 0..count {
            mempool.subscription_failures.push(produce_error());
        }
    }

    /// Every snapshot page request, in call order.
    #[must_use]
    pub fn mempool_snapshot_requests(&self) -> Vec<MempoolSnapshotRequest> {
        self.mempool().lock().snapshot_requests.clone()
    }

    /// Start position of every mempool event subscription, in call order.
    #[must_use]
    pub fn mempool_subscription_starts(&self) -> Vec<MempoolEventStreamStart> {
        self.mempool().lock().subscription_starts.clone()
    }
}

#[async_trait]
impl MempoolSource for MockChainSource {
    async fn mempool_snapshot(
        &self,
        request: MempoolSnapshotRequest,
    ) -> Result<MempoolSnapshotPage, ChainSourceError> {
        let chain_epoch = self.visible_epoch();
        self.mempool().lock().snapshot_page(&request, chain_epoch)
    }

    async fn mempool_event_envelopes(
        &self,
        start: MempoolEventStreamStart,
    ) -> Result<MempoolEventEnvelopeStream, ChainSourceError> {
        self.mempool().lock().subscribe(&start)
    }
}

/// Shared mempool state of one mock.
pub(crate) type MockMempoolState = std::sync::Arc<Mutex<MockMempool>>;

fn event_cursor(network: Network, sequence: u64) -> MempoolEventCursor {
    MempoolEventCursor::from_bytes(network, sequence.to_be_bytes().to_vec())
}

fn cursor_sequence(cursor: &MempoolEventCursor) -> Option<u64> {
    let bytes: [u8; 8] = cursor.as_bytes().try_into().ok()?;
    Some(u64::from_be_bytes(bytes))
}

fn page_cursor(walk_id: u64, offset: usize) -> Vec<u8> {
    let mut bytes = walk_id.to_be_bytes().to_vec();
    bytes.extend_from_slice(&u64::try_from(offset).unwrap_or(u64::MAX).to_be_bytes());
    bytes
}

fn parse_page_cursor(cursor_bytes: &[u8]) -> Option<(u64, usize)> {
    let walk_id: [u8; 8] = cursor_bytes.get(..8)?.try_into().ok()?;
    let offset: [u8; 8] = cursor_bytes.get(8..)?.try_into().ok()?;
    Some((
        u64::from_be_bytes(walk_id),
        usize::try_from(u64::from_be_bytes(offset)).ok()?,
    ))
}
