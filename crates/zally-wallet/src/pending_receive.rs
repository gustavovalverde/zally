//! Advisory observation of shielded payments to an account that are still unmined.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{Stream, StreamExt as _};
use tokio::time::sleep;
use tracing::warn;
use zally_chain::{
    BlockId, ChainSourceError, FailurePosture, MempoolEvent, MempoolEventEnvelopeStream,
    MempoolEventStreamStart, MempoolEvictionReason, MempoolSnapshotRequest, MempoolSource,
    MempoolTransaction, ShieldedPool,
};
use zally_core::{AccountId, BlockHeight, Network, TxId, Zatoshis};
use zcash_client_backend::{TransferType, decrypt_transaction};
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::{BlockHeight as UpstreamBlockHeight, BranchId};

use crate::error::WalletError;
use crate::retry::{RetryPolicy, next_backoff_ms};
use crate::sync::shielded_pool_for;

/// Most transactions one snapshot page may carry. A page holds full transaction bytes, so the
/// bound caps the memory one read can take.
const SNAPSHOT_PAGE_ENTRY_COUNT: NonZeroU32 = match NonZeroU32::new(32) {
    Some(entry_count) => entry_count,
    None => NonZeroU32::MIN,
};

/// A shielded output that pays an account in a transaction the chain source holds unmined.
///
/// The transaction can still be evicted, replaced, or left unmined. Match the note to
/// [`crate::WalletEvent::ShieldedReceiveObserved`] by `tx_id`, `pool`, and `output_index`, then
/// apply the host's confirmation policy. Only outputs to the account's external receivers
/// appear. Change and other internal outputs never do, and the memo is not read into the record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub struct PendingShieldedReceive {
    /// Network the chain source observed the transaction on.
    pub network: Network,
    /// Account the output pays.
    pub account_id: AccountId,
    /// Transaction that carries the output.
    pub tx_id: TxId,
    /// Shielded pool of the output.
    pub pool: ShieldedPool,
    /// Sapling output index, or Orchard or Ironwood action index, depending on `pool`.
    pub output_index: u32,
    /// Note value.
    pub amount_zat: Zatoshis,
    /// The chain source's visible tip height when it first observed the transaction.
    pub observed_at_height: BlockHeight,
}

/// One change to an account's pending shielded receives, yielded by
/// [`crate::Wallet::observe_pending_receives`].
///
/// Applied in order, updates keep the current set: [`Self::Snapshot`] replaces it,
/// [`Self::Added`] inserts one transaction's receives, and [`Self::Removed`] deletes them.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PendingReceiveUpdate {
    /// Every pending receive of the account, replacing every receive reported before.
    ///
    /// The first update of an observation. It comes again whenever the chain source can no
    /// longer resume its event stream. Short-lived transactions during the gap may be absent.
    Snapshot {
        /// The pending receives, ordered by transaction ID, pool, and output index.
        receives: Vec<PendingShieldedReceive>,
    },
    /// A transaction that pays the account entered the mempool, possibly again after a reorg.
    Added {
        /// Every output of the transaction that pays the account.
        receives: Vec<PendingShieldedReceive>,
    },
    /// A transaction reported earlier left the mempool.
    Removed {
        /// Transaction that left.
        tx_id: TxId,
        /// The receives reported for the transaction.
        receives: Vec<PendingShieldedReceive>,
        /// Why it left.
        removal: PendingReceiveRemoval,
    },
}

/// Why a pending transaction left the mempool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PendingReceiveRemoval {
    /// The source stopped reporting the transaction as pending. The canonical scan
    /// may still find the transaction in a block, including after an unknown eviction.
    Invalidated {
        /// Why the node removed it.
        reason: MempoolEvictionReason,
    },
    /// The source observed the transaction mined. Wallet sync establishes inclusion in the
    /// canonical chain. A reorg can return the transaction to the mempool.
    Mined {
        /// Block the source observed mining it.
        mined_block: BlockId,
    },
}

/// Stream returned by [`crate::Wallet::observe_pending_receives`]. It ends after its first
/// error.
pub type PendingReceiveStream =
    Pin<Box<dyn Stream<Item = Result<PendingReceiveUpdate, WalletError>> + Send>>;

/// Why a transaction the mempool source served failed verification.
///
/// Carried by [`WalletError::MempoolTransactionUnverified`]. No variant carries transaction
/// bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum MempoolTransactionDefect {
    /// The bytes are not a transaction this build can read.
    #[error("the bytes are not a transaction this build can read")]
    Unparseable,
    /// Bytes follow the serialized transaction.
    #[error("{trailing_byte_count} bytes follow the transaction")]
    TrailingBytes {
        /// Count of bytes after the transaction.
        trailing_byte_count: usize,
    },
    /// The bytes commit to another transaction ID than the source reported.
    #[error("the bytes commit to transaction {parsed_tx_id}")]
    TransactionIdMismatch {
        /// ID the bytes commit to.
        parsed_tx_id: TxId,
    },
    /// The source reported a first-observation height no block can follow.
    #[error("observed at height {observed_at_height}, which no block can follow")]
    ObservedHeightOutOfRange {
        /// Height the source reported.
        observed_at_height: BlockHeight,
    },
    /// A note decrypted for the account is worth more than the money supply.
    #[error("a decrypted note exceeds the money supply")]
    NoteAmountOutOfRange,
}

/// Starts observing `account_id`'s pending receives through `source`.
pub(crate) fn observe_pending_receives(
    network: Network,
    account_id: AccountId,
    ufvk: UnifiedFullViewingKey,
    source: Arc<dyn MempoolSource>,
    retry_policy: RetryPolicy,
) -> PendingReceiveStream {
    let observer = PendingReceiveObserver {
        decryption: Arc::new(IncomingDecryption {
            network,
            account_id,
            viewing_keys: HashMap::from([(account_id, ufvk)]),
        }),
        source,
        recovery: RecoveryBudget::new(retry_policy),
        pending: HashMap::new(),
        position: ObserverPosition::ReadSnapshot,
    };
    Box::pin(futures_util::stream::unfold(
        observer,
        |mut observer| async move {
            let update = observer.next_update().await?;
            Some((update, observer))
        },
    ))
}

/// The receives already reported, and where the next update comes from.
struct PendingReceiveObserver {
    decryption: Arc<IncomingDecryption>,
    source: Arc<dyn MempoolSource>,
    recovery: RecoveryBudget,
    pending: HashMap<TxId, Vec<PendingShieldedReceive>>,
    position: ObserverPosition,
}

enum ObserverPosition {
    ReadSnapshot,
    Subscribe(MempoolEventStreamStart),
    Follow {
        has_progress: bool,
        events: MempoolEventEnvelopeStream,
        resume: MempoolEventStreamStart,
    },
    Finished,
}

impl PendingReceiveObserver {
    async fn next_update(&mut self) -> Option<Result<PendingReceiveUpdate, WalletError>> {
        loop {
            let step = match std::mem::replace(&mut self.position, ObserverPosition::Finished) {
                ObserverPosition::Finished => return None,
                ObserverPosition::ReadSnapshot => self.read_snapshot().await.map(Some),
                ObserverPosition::Subscribe(start) => self.subscribe(start).await.map(|()| None),
                ObserverPosition::Follow {
                    events,
                    resume,
                    has_progress,
                } => self.follow(events, resume, has_progress).await,
            };
            match step {
                Ok(Some(update)) => return Some(Ok(update)),
                Ok(None) => {}
                Err(error) => return Some(Err(error)),
            }
        }
    }

    async fn recover(
        &mut self,
        error: ChainSourceError,
        read_label: &'static str,
    ) -> Result<Recovery, WalletError> {
        if let ChainSourceError::NetworkMismatch {
            chain_source_network,
            requested_network,
        } = error
        {
            // A foreign entry and a foreign epoch can put the wallet network on opposite sides.
            let storage = self.decryption.network;
            let requested = if chain_source_network == storage {
                requested_network
            } else {
                chain_source_network
            };
            return Err(WalletError::NetworkMismatch { storage, requested });
        }
        self.recovery.recover(error, read_label).await
    }

    async fn read_snapshot(&mut self) -> Result<PendingReceiveUpdate, WalletError> {
        let mut request = MempoolSnapshotRequest::first_page(SNAPSHOT_PAGE_ENTRY_COUNT);
        let mut walked: HashMap<TxId, Vec<PendingShieldedReceive>> = HashMap::new();
        loop {
            let page = match self.source.mempool_snapshot(request.clone()).await {
                Ok(page) => page,
                Err(error) => {
                    if self.recover(error, "mempool_snapshot").await? == Recovery::ReadFreshSnapshot
                    {
                        request = MempoolSnapshotRequest::first_page(SNAPSHOT_PAGE_ENTRY_COUNT);
                        walked.clear();
                    }
                    continue;
                }
            };
            self.decryption
                .check_network(page.chain_epoch().network())?;
            let decrypted = Arc::clone(&self.decryption)
                .decrypt_off_runtime(page.transactions().to_vec())
                .await?;
            walked.extend(
                decrypted
                    .into_iter()
                    .filter_map(|receives| Some((receives.first()?.tx_id, receives))),
            );
            if let Some(next_request) = page.next_page_request() {
                request = next_request;
                continue;
            }
            self.pending = walked;
            self.position = ObserverPosition::Subscribe(page.event_stream_start());
            let mut receives = self.pending.values().flatten().copied().collect::<Vec<_>>();
            receives.sort_by(|left, right| {
                (left.tx_id.as_bytes(), left.pool, left.output_index).cmp(&(
                    right.tx_id.as_bytes(),
                    right.pool,
                    right.output_index,
                ))
            });
            return Ok(PendingReceiveUpdate::Snapshot { receives });
        }
    }

    async fn subscribe(&mut self, start: MempoolEventStreamStart) -> Result<(), WalletError> {
        self.position = match self.source.mempool_event_envelopes(start.clone()).await {
            Ok(events) => ObserverPosition::Follow {
                events,
                resume: start,
                has_progress: false,
            },
            Err(error) => match self.recover(error, "mempool_event_envelopes").await? {
                Recovery::RetrySameRead => ObserverPosition::Subscribe(start),
                Recovery::ReadFreshSnapshot => ObserverPosition::ReadSnapshot,
            },
        };
        Ok(())
    }

    async fn follow(
        &mut self,
        mut events: MempoolEventEnvelopeStream,
        resume: MempoolEventStreamStart,
        has_progress: bool,
    ) -> Result<Option<PendingReceiveUpdate>, WalletError> {
        let error = match events.next().await {
            Some(Ok(envelope)) => {
                self.decryption.check_network(envelope.cursor.network())?;
                let update = self.apply(envelope.event).await?;
                self.recovery.record_progress();
                self.position = ObserverPosition::Follow {
                    events,
                    resume: MempoolEventStreamStart::AfterCursor(envelope.cursor),
                    has_progress: true,
                };
                return Ok(update);
            }
            Some(Err(error)) => error,
            None if has_progress => {
                self.position = ObserverPosition::Subscribe(resume);
                return Ok(None);
            }
            None => ChainSourceError::Unavailable {
                reason: "the mempool event stream ended".to_owned(),
            },
        };
        drop(events);
        self.position = match self.recover(error, "mempool_event_envelopes").await? {
            Recovery::RetrySameRead => ObserverPosition::Subscribe(resume),
            Recovery::ReadFreshSnapshot => ObserverPosition::ReadSnapshot,
        };
        Ok(None)
    }

    async fn apply(
        &mut self,
        event: MempoolEvent,
    ) -> Result<Option<PendingReceiveUpdate>, WalletError> {
        self.decryption.check_network(event.network())?;
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "ADR-0012 ends the stream on an event kind this build does not know"
        )]
        match event {
            MempoolEvent::Added { transaction } => {
                let tx_id = transaction.tx_id();
                if self.pending.contains_key(&tx_id) {
                    return Ok(None);
                }
                let decrypted = Arc::clone(&self.decryption)
                    .decrypt_off_runtime(vec![transaction])
                    .await?;
                let Some(receives) = decrypted.into_iter().next() else {
                    return Ok(None);
                };
                self.pending.insert(tx_id, receives.clone());
                Ok(Some(PendingReceiveUpdate::Added { receives }))
            }
            MempoolEvent::Invalidated { tx_id, reason, .. } => {
                Ok(self.remove(tx_id, PendingReceiveRemoval::Invalidated { reason }))
            }
            MempoolEvent::Mined {
                tx_id, mined_block, ..
            } => Ok(self.remove(tx_id, PendingReceiveRemoval::Mined { mined_block })),
            _ => Err(ChainSourceError::UnsupportedResponse {
                response: "MempoolEvent",
            }
            .into()),
        }
    }

    fn remove(
        &mut self,
        tx_id: TxId,
        removal: PendingReceiveRemoval,
    ) -> Option<PendingReceiveUpdate> {
        let receives = self.pending.remove(&tx_id)?;
        Some(PendingReceiveUpdate::Removed {
            tx_id,
            receives,
            removal,
        })
    }
}

/// The account's viewing key and the vocabulary its receives carry.
struct IncomingDecryption {
    network: Network,
    account_id: AccountId,
    viewing_keys: HashMap<AccountId, UnifiedFullViewingKey>,
}

impl IncomingDecryption {
    fn check_network(&self, observed_network: Network) -> Result<(), WalletError> {
        if observed_network == self.network {
            Ok(())
        } else {
            Err(WalletError::NetworkMismatch {
                storage: self.network,
                requested: observed_network,
            })
        }
    }

    /// Verifies and trial-decrypts `transactions` on a blocking thread, returning the receives
    /// of each transaction that pays the account.
    async fn decrypt_off_runtime(
        self: Arc<Self>,
        transactions: Vec<MempoolTransaction>,
    ) -> Result<Vec<Vec<PendingShieldedReceive>>, WalletError> {
        tokio::task::spawn_blocking(move || {
            transactions
                .iter()
                .map(|transaction| self.decrypt(transaction))
                .filter(|decrypted| !matches!(decrypted, Ok(receives) if receives.is_empty()))
                .collect()
        })
        .await
        .map_err(|error| WalletError::BlockingTaskFailed {
            reason: error.to_string(),
        })?
    }

    fn decrypt(
        &self,
        transaction: &MempoolTransaction,
    ) -> Result<Vec<PendingShieldedReceive>, WalletError> {
        self.check_network(transaction.network())?;
        let tx_id = transaction.tx_id();
        let unverified = |defect| WalletError::MempoolTransactionUnverified { tx_id, defect };
        let observed_at_height = transaction.observed_at_height();
        let mempool_height = observed_at_height.as_u32().checked_add(1).ok_or_else(|| {
            unverified(MempoolTransactionDefect::ObservedHeightOutOfRange { observed_at_height })
        })?;
        let params = self.network.to_parameters();
        let branch_id =
            BranchId::for_height(&params, UpstreamBlockHeight::from_u32(mempool_height));
        let mut unread_bytes = transaction.raw_tx_bytes();
        let parsed = Transaction::read(&mut unread_bytes, branch_id)
            .map_err(|_| unverified(MempoolTransactionDefect::Unparseable))?;
        if !unread_bytes.is_empty() {
            return Err(unverified(MempoolTransactionDefect::TrailingBytes {
                trailing_byte_count: unread_bytes.len(),
            }));
        }
        let parsed_tx_id = TxId::from_bytes(*parsed.txid().as_ref());
        if parsed_tx_id != tx_id {
            return Err(unverified(
                MempoolTransactionDefect::TransactionIdMismatch { parsed_tx_id },
            ));
        }
        let decrypted = decrypt_transaction(
            &params,
            None,
            Some(observed_at_height.into()),
            &parsed,
            &self.viewing_keys,
        );
        let sapling = decrypted
            .sapling_outputs()
            .iter()
            .filter(|output| output.transfer_type() == TransferType::Incoming)
            .map(|output| {
                (
                    output.value_pool(),
                    output.index(),
                    output.note().value().inner(),
                )
            });
        let orchard_family = decrypted
            .orchard_outputs()
            .iter()
            .chain(decrypted.ironwood_outputs())
            .filter(|output| output.transfer_type() == TransferType::Incoming)
            .map(|output| {
                (
                    output.value_pool(),
                    output.index(),
                    output.note().0.value().inner(),
                )
            });
        sapling
            .chain(orchard_family)
            .map(|(pool, output_index, note_zat)| {
                Ok(PendingShieldedReceive {
                    network: self.network,
                    account_id: self.account_id,
                    tx_id,
                    pool: shielded_pool_for(pool),
                    output_index: u32::try_from(output_index)
                        .map_err(|_| unverified(MempoolTransactionDefect::Unparseable))?,
                    amount_zat: Zatoshis::try_from(note_zat)
                        .map_err(|_| unverified(MempoolTransactionDefect::NoteAmountOutOfRange))?,
                    observed_at_height,
                })
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Recovery {
    RetrySameRead,
    ReadFreshSnapshot,
}

/// Consecutive failed mempool reads the observation still tolerates, under the wallet's
/// [`RetryPolicy`].
struct RecoveryBudget {
    policy: RetryPolicy,
    failure_count: u32,
    backoff_ms: u32,
}

impl RecoveryBudget {
    const fn new(policy: RetryPolicy) -> Self {
        Self {
            policy,
            failure_count: 0,
            backoff_ms: policy.initial_backoff_ms,
        }
    }

    /// Classifies a failed read and backs off before the next one, or returns the failure
    /// once it allows no recovery or the budget is spent.
    async fn recover(
        &mut self,
        error: ChainSourceError,
        read_label: &'static str,
    ) -> Result<Recovery, WalletError> {
        let posture = error.posture();
        let recovery = if posture == FailurePosture::Retryable {
            Recovery::RetrySameRead
        } else if posture == FailurePosture::Restartable
            || matches!(error, ChainSourceError::MempoolCursorInvalid)
        {
            Recovery::ReadFreshSnapshot
        } else {
            return Err(error.into());
        };
        self.failure_count = self.failure_count.saturating_add(1);
        if self.failure_count >= self.policy.max_attempts {
            return Err(error.into());
        }
        warn!(
            target: "zally::pending_receive",
            event = "mempool_read_recovery",
            read = read_label,
            posture = posture.label(),
            attempts = self.failure_count,
            delay_ms = self.backoff_ms,
            "mempool read failed; recovering"
        );
        sleep(Duration::from_millis(u64::from(self.backoff_ms))).await;
        self.backoff_ms = next_backoff_ms(self.policy, self.backoff_ms);
        Ok(recovery)
    }

    const fn record_progress(&mut self) {
        self.failure_count = 0;
        self.backoff_ms = self.policy.initial_backoff_ms;
    }
}

#[cfg(test)]
mod tests {
    use zally_chain::{MempoolEventCursor, MempoolEventEnvelope};
    use zally_testkit::MockChainSource;

    use super::*;

    fn observer(source_network: Network) -> PendingReceiveObserver {
        PendingReceiveObserver {
            decryption: Arc::new(IncomingDecryption {
                network: Network::regtest(),
                account_id: AccountId::from_uuid(uuid::Uuid::nil()),
                viewing_keys: HashMap::new(),
            }),
            source: Arc::new(MockChainSource::new(source_network)),
            recovery: RecoveryBudget::new(RetryPolicy::default()),
            pending: HashMap::new(),
            position: ObserverPosition::ReadSnapshot,
        }
    }

    async fn assert_foreign_network_ends_stream(mut observation: PendingReceiveObserver) {
        assert!(matches!(
            observation.next_update().await,
            Some(Err(WalletError::NetworkMismatch {
                storage,
                requested: Network::Testnet,
            })) if storage == Network::regtest()
        ));
        assert!(observation.next_update().await.is_none());
    }

    #[tokio::test]
    async fn a_source_mismatch_always_names_the_wallet_network_as_storage() {
        let local = Network::regtest();
        for (chain_source_network, requested_network) in
            [(Network::Testnet, local), (local, Network::Testnet)]
        {
            let source = Arc::new(MockChainSource::new(local));
            source
                .handle()
                .fail_mempool_snapshots_next(1, || ChainSourceError::NetworkMismatch {
                    chain_source_network,
                    requested_network,
                });
            let mut observation = observer(local);
            observation.source = source;
            assert_foreign_network_ends_stream(observation).await;
        }
    }

    #[tokio::test]
    async fn a_foreign_snapshot_page_ends_observation_even_if_empty() {
        assert_foreign_network_ends_stream(observer(Network::Testnet)).await;
    }

    #[tokio::test]
    async fn a_foreign_event_or_cursor_ends_observation_before_removal() {
        let local = Network::regtest();
        for (cursor_network, event_network) in
            [(Network::Testnet, local), (local, Network::Testnet)]
        {
            let envelope = MempoolEventEnvelope::new(
                MempoolEventCursor::from_bytes(cursor_network, vec![1]),
                1,
                MempoolEvent::Invalidated {
                    network: event_network,
                    tx_id: TxId::from_bytes([0; 32]),
                    reason: MempoolEvictionReason::Unknown,
                },
            );
            let mut observation = observer(local);
            observation.position = ObserverPosition::Follow {
                events: Box::pin(futures_util::stream::iter([Ok(envelope)])),
                resume: MempoolEventStreamStart::EarliestRetained,
                has_progress: false,
            };
            assert_foreign_network_ends_stream(observation).await;
        }
    }
}
