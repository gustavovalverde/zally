//! [`MempoolSource`] for [`ZinderChainSource`], backed by the endpoint's mempool snapshot and
//! mempool-event stream.
//!
//! Neither read joins the capabilities ordinary sync requires: an endpoint without mempool
//! capabilities still serves `ChainSource`, and only these calls fail with
//! [`ChainSourceError::CapabilitiesUnavailable`].

use async_trait::async_trait;
use futures_util::StreamExt as _;
use zally_core::{BlockHash, BlockHeight, Network, TxId};
use zinder_client::{
    Capability, ErrorReason, EventStreamStart as ZinderEventStreamStart, IndexerError,
    MempoolEntry as ZinderMempoolEntry, MempoolEvent as ZinderMempoolEvent,
    MempoolEventCursor as ZinderMempoolEventCursor,
    MempoolEventEnvelope as ZinderMempoolEventEnvelope,
    MempoolEvictionReason as ZinderMempoolEvictionReason,
    MempoolSnapshotCursor as ZinderMempoolSnapshotCursor,
    MempoolSnapshotRequest as ZinderMempoolSnapshotRequest,
    MempoolSnapshotView as ZinderMempoolSnapshotView,
};

use super::{ZinderChainSource, translate_chain_epoch};
use crate::error::ChainSourceError;
use crate::mempool_source::{
    MempoolEvent, MempoolEventCursor, MempoolEventEnvelope, MempoolEventEnvelopeStream,
    MempoolEventStreamStart, MempoolEvictionReason, MempoolSnapshotPage, MempoolSnapshotRequest,
    MempoolSource, MempoolTransaction,
};
use crate::source::BlockId;

#[async_trait]
impl MempoolSource for ZinderChainSource {
    async fn mempool_snapshot(
        &self,
        request: MempoolSnapshotRequest,
    ) -> Result<MempoolSnapshotPage, ChainSourceError> {
        if let Some(requested_network) = request.network()
            && requested_network != self.network
        {
            return Err(ChainSourceError::NetworkMismatch {
                chain_source_network: self.network,
                requested_network,
            });
        }
        self.ensure_capabilities(&[Capability::MempoolSnapshot])
            .await?;
        let view = self
            .inner
            .mempool_snapshot(ZinderMempoolSnapshotRequest {
                max_entries: request.max_entry_count().get(),
                from_cursor: request
                    .page_cursor_bytes()
                    .map(ZinderMempoolSnapshotCursor::from_bytes),
            })
            .await
            .map_err(|error| {
                if let IndexerError::MalformedResponse { field, .. } = error {
                    ChainSourceError::MalformedMempoolSnapshot {
                        reason: format!("invalid snapshot field {field}"),
                    }
                } else {
                    map_mempool_error(error)
                }
            })?;
        translate_snapshot_page(view, &request, self.network)
    }

    async fn mempool_event_envelopes(
        &self,
        start: MempoolEventStreamStart,
    ) -> Result<MempoolEventEnvelopeStream, ChainSourceError> {
        if let MempoolEventStreamStart::AfterCursor(cursor) = &start
            && cursor.network() != self.network
        {
            return Err(ChainSourceError::NetworkMismatch {
                chain_source_network: self.network,
                requested_network: cursor.network(),
            });
        }
        self.ensure_capabilities(&[Capability::MempoolEvents])
            .await?;
        let zinder_start = match start {
            MempoolEventStreamStart::AfterCursor(cursor) => ZinderEventStreamStart::AfterCursor(
                ZinderMempoolEventCursor::from_bytes(cursor.into_bytes()),
            ),
            MempoolEventStreamStart::EarliestRetained => ZinderEventStreamStart::EarliestRetained,
        };
        let stream = self
            .inner
            .mempool_events(zinder_start)
            .await
            .map_err(map_mempool_error)?;
        // Zinder 0.29 retains 65,536 cursors or 8 MiB per stream. End early so a consumer
        // can resume normally before the client reports capacity as a malformed response.
        Ok(bounded_event_stream(
            stream,
            self.network,
            32_768,
            4 * 1024 * 1024,
        ))
    }
}

fn bounded_event_stream(
    stream: zinder_client::MempoolEventStream,
    network: Network,
    max_events: usize,
    max_cursor_bytes: usize,
) -> MempoolEventEnvelopeStream {
    let session = Some((stream, max_events, max_cursor_bytes));
    Box::pin(futures_util::stream::unfold(
        session,
        move |session| async move {
            let (mut stream, remaining_events, remaining_bytes) = session?;
            if remaining_events == 0 || remaining_bytes == 0 {
                return None;
            }
            let envelope = match stream.next().await? {
                Ok(envelope) => translate_event_envelope(envelope, network),
                Err(error) => Err(map_mempool_error(error)),
            };
            // Never deliver an event after a gap.
            let next = envelope.as_ref().ok().map(|event| {
                (
                    stream,
                    remaining_events - 1,
                    remaining_bytes.saturating_sub(event.cursor.as_bytes().len()),
                )
            });
            Some((envelope, next))
        },
    ))
}

/// Maps a failed mempool read. Both expired cursors share one recovery, a fresh snapshot,
/// which Zinder names `RetryPolicy::RefreshMempoolSnapshot`.
#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "IndexerError is non-exhaustive; every other error keeps the shared mapping"
)]
fn map_mempool_error(error: IndexerError) -> ChainSourceError {
    match error {
        IndexerError::RemoteFailure {
            reason: ErrorReason::MempoolEventCursorExpired | ErrorReason::SnapshotPageCursorExpired,
            ..
        } => ChainSourceError::MempoolCursorExpired,
        IndexerError::RemoteFailure {
            reason: ErrorReason::SnapshotPageCursorInvalid,
            ..
        } => ChainSourceError::MempoolCursorInvalid,
        other => ZinderChainSource::map_indexer_error(other),
    }
}

fn translate_snapshot_page(
    view: ZinderMempoolSnapshotView,
    request: &MempoolSnapshotRequest,
    network: Network,
) -> Result<MempoolSnapshotPage, ChainSourceError> {
    let chain_epoch = translate_chain_epoch(view.chain_epoch, network)?;
    let source_tip = BlockId {
        height: BlockHeight::from(view.source_tip.height.value()),
        hash: BlockHash::from_bytes(view.source_tip.hash.as_bytes()),
    };
    if source_tip != chain_epoch.visible_tip() {
        return Err(ChainSourceError::MalformedMempoolSnapshot {
            reason: "source tip differs from the epoch's visible tip".to_owned(),
        });
    }
    let transactions = view
        .entries
        .iter()
        .map(|entry| translate_entry(entry, network))
        .collect::<Result<Vec<_>, _>>()?;
    MempoolSnapshotPage::new(
        request,
        chain_epoch,
        view.snapshot_age_millis,
        view.events_resume_cursor
            .map(|cursor| MempoolEventCursor::from_bytes(network, cursor.as_bytes())),
        transactions,
        view.next_cursor.map(|cursor| cursor.as_bytes().to_vec()),
    )
}

fn translate_entry(
    entry: &ZinderMempoolEntry,
    network: Network,
) -> Result<MempoolTransaction, ChainSourceError> {
    let first_seen_epoch = translate_chain_epoch(entry.first_seen_chain_epoch(), network)?;
    Ok(MempoolTransaction::new(
        first_seen_epoch.network(),
        TxId::from_bytes(entry.transaction_id().as_bytes()),
        entry.raw_transaction_bytes().as_slice().to_vec(),
        first_seen_epoch.visible_tip().height,
    ))
}

fn translate_event_envelope(
    envelope: ZinderMempoolEventEnvelope,
    network: Network,
) -> Result<MempoolEventEnvelope, ChainSourceError> {
    let ZinderMempoolEventEnvelope {
        cursor,
        event_sequence,
        event,
        ..
    } = envelope;
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "non_exhaustive zinder mempool events fail closed on unknown variants"
    )]
    let event = match event {
        ZinderMempoolEvent::Added { entry } => MempoolEvent::Added {
            transaction: translate_entry(&entry, network)?,
        },
        ZinderMempoolEvent::Invalidated {
            transaction_id,
            reason,
        } => MempoolEvent::Invalidated {
            network,
            tx_id: TxId::from_bytes(transaction_id.as_bytes()),
            reason: translate_eviction_reason(reason),
        },
        ZinderMempoolEvent::Mined {
            transaction_id,
            mined_height,
            block_hash,
        } => MempoolEvent::Mined {
            network,
            tx_id: TxId::from_bytes(transaction_id.as_bytes()),
            mined_block: BlockId {
                height: BlockHeight::from(mined_height.value()),
                hash: BlockHash::from_bytes(block_hash.as_bytes()),
            },
        },
        _ => {
            return Err(ChainSourceError::UnsupportedResponse {
                response: "MempoolEvent",
            });
        }
    };
    Ok(MempoolEventEnvelope::new(
        MempoolEventCursor::from_bytes(network, cursor.as_bytes()),
        event_sequence,
        event,
    ))
}

#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "a removal reason this build does not know still reports a removal without mining"
)]
const fn translate_eviction_reason(reason: ZinderMempoolEvictionReason) -> MempoolEvictionReason {
    match reason {
        ZinderMempoolEvictionReason::Conflict => MempoolEvictionReason::Conflict,
        ZinderMempoolEvictionReason::Expired => MempoolEvictionReason::Expired,
        ZinderMempoolEvictionReason::LowFee => MempoolEvictionReason::LowFee,
        ZinderMempoolEvictionReason::NodeRejected => MempoolEvictionReason::NodeRejected,
        _ => MempoolEvictionReason::Unknown,
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "tests panic on fixture and lock outcomes that contradict the case under test"
)]
mod tests {
    use std::collections::VecDeque;
    use std::num::NonZeroU32;
    use std::sync::{Arc, Mutex};

    use futures_util::TryStreamExt as _;
    use zally_core::FailurePosture;
    use zinder_client::{
        BlockBlobArtifact, BlockHeader, BlockHeightRange, BlockSelector, ChainEpochPin,
        ChainEventCursor, ChainEventStream, ChainEventStreamFamily, ChainIndex,
        ChainValuePoolsAtTip, CompactBlock, CompactBlockNullifiers, CompactRangeQuery, IndexStream,
        MempoolEventStream, NetworkUpgradeActivations, RawTransactionBytes, RetryPolicy,
        ServerInfo, StandardFee, SubtreeRootArtifact, SubtreeRootRange,
        TransactionBroadcastOutcome, TransactionId, TransparentAddressBalance,
        TransparentAddressTxIdsQuery, TransparentAddressTxIdsStream,
        TransparentAddressUnspentOutputsQuery, TransparentAddressUnspentOutputsStream,
        TransparentLockHash, TransparentOutPoint, TransparentOutpointSpendStatuses,
        TreeStateArtifact, TxStatus,
    };
    use zinder_core::{
        ArtifactSchemaVersion, BlockHash as ZinderBlockHash, BlockHeight as ZinderBlockHeight,
        BlockId as ZinderBlockId, ChainEpoch as ZinderChainEpoch,
        ChainEpochId as ZinderChainEpochId, ChainTipMetadata, CompactTransactionData,
        MempoolObservation, Network as ZinderNetwork, UnixTimestampMillis,
    };

    use super::*;
    use crate::ChainSource;
    use crate::zinder_source::ZinderCapabilitySet;

    const VISIBLE_TIP_HEIGHT: u32 = 100;
    const OBSERVED_TIP_HEIGHT: u32 = 90;

    type ScriptedEvents = Vec<Result<ZinderMempoolEventEnvelope, IndexerError>>;

    /// Endpoint fake that answers only the two mempool reads, from a script, and records what
    /// it was asked.
    #[derive(Default)]
    struct ScriptedMempoolIndex {
        snapshot_answers: Mutex<VecDeque<Result<ZinderMempoolSnapshotView, IndexerError>>>,
        snapshot_requests: Mutex<Vec<ZinderMempoolSnapshotRequest>>,
        event_answer: Mutex<Option<Result<ScriptedEvents, IndexerError>>>,
        event_starts: Mutex<Vec<ZinderEventStreamStart<ZinderMempoolEventCursor>>>,
    }

    impl ScriptedMempoolIndex {
        fn with_snapshot_pages(
            answers: impl IntoIterator<Item = Result<ZinderMempoolSnapshotView, IndexerError>>,
        ) -> Self {
            Self {
                snapshot_answers: Mutex::new(answers.into_iter().collect()),
                ..Self::default()
            }
        }

        fn with_events(answer: Result<ScriptedEvents, IndexerError>) -> Self {
            Self {
                event_answer: Mutex::new(Some(answer)),
                ..Self::default()
            }
        }

        fn snapshot_requests(&self) -> Vec<ZinderMempoolSnapshotRequest> {
            self.snapshot_requests.lock().expect("lock").clone()
        }

        fn event_starts(&self) -> Vec<ZinderEventStreamStart<ZinderMempoolEventCursor>> {
            self.event_starts.lock().expect("lock").clone()
        }
    }

    fn unused_read() -> IndexerError {
        IndexerError::ServiceUnavailable {
            reason: "the mempool tests never read this".to_owned(),
        }
    }

    #[async_trait]
    impl ChainIndex for ScriptedMempoolIndex {
        async fn current_epoch(&self) -> Result<ZinderChainEpoch, IndexerError> {
            Err(unused_read())
        }
        async fn network_upgrade_activations(
            &self,
        ) -> Result<NetworkUpgradeActivations, IndexerError> {
            Err(unused_read())
        }
        async fn visible_tip_block(
            &self,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<ZinderBlockId, IndexerError> {
            Err(unused_read())
        }
        async fn settled_tip_block(
            &self,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<ZinderBlockId, IndexerError> {
            Err(unused_read())
        }
        async fn block_id_by_selector(
            &self,
            _selector: BlockSelector,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<ZinderBlockId, IndexerError> {
            Err(unused_read())
        }
        async fn block_header_by_selector(
            &self,
            _selector: BlockSelector,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<BlockHeader, IndexerError> {
            Err(unused_read())
        }
        async fn compact_block_at(
            &self,
            _height: ZinderBlockHeight,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<CompactBlock, IndexerError> {
            Err(unused_read())
        }
        async fn compact_blocks_in_range(
            &self,
            _block_range: BlockHeightRange,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<IndexStream<CompactBlock>, IndexerError> {
            Err(unused_read())
        }
        async fn full_block_at(
            &self,
            _height: ZinderBlockHeight,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<BlockBlobArtifact, IndexerError> {
            Err(unused_read())
        }
        async fn full_blocks_in_range(
            &self,
            _block_range: BlockHeightRange,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<IndexStream<BlockBlobArtifact>, IndexerError> {
            Err(unused_read())
        }
        async fn tree_state_at(
            &self,
            _height: ZinderBlockHeight,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<TreeStateArtifact, IndexerError> {
            Err(unused_read())
        }
        async fn latest_tree_state_checkpoint(
            &self,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<TreeStateArtifact, IndexerError> {
            Err(unused_read())
        }
        async fn subtree_roots_in_range(
            &self,
            _subtree_root_range: SubtreeRootRange,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<Vec<SubtreeRootArtifact>, IndexerError> {
            Err(unused_read())
        }
        async fn transaction_by_id(
            &self,
            _transaction_id: TransactionId,
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<TxStatus, IndexerError> {
            Err(unused_read())
        }
        async fn transparent_address_unspent_outputs(
            &self,
            _query: TransparentAddressUnspentOutputsQuery,
        ) -> Result<TransparentAddressUnspentOutputsStream, IndexerError> {
            Err(unused_read())
        }
        async fn transparent_address_tx_ids_in_range(
            &self,
            _query: TransparentAddressTxIdsQuery,
        ) -> Result<TransparentAddressTxIdsStream, IndexerError> {
            Err(unused_read())
        }
        async fn transparent_outpoint_spend_status(
            &self,
            _outpoints: &[TransparentOutPoint],
            _at_epoch_id: Option<ChainEpochPin>,
        ) -> Result<TransparentOutpointSpendStatuses, IndexerError> {
            Err(unused_read())
        }
        async fn scan_compact_nullifiers(
            &self,
            _query: CompactRangeQuery,
        ) -> Result<IndexStream<CompactBlockNullifiers>, IndexerError> {
            Err(unused_read())
        }
        async fn transparent_address_balances(
            &self,
            _addresses: &[TransparentLockHash],
            _at_epoch: Option<ChainEpochPin>,
        ) -> Result<TransparentAddressBalance, IndexerError> {
            Err(unused_read())
        }
        async fn transparent_addresses_unspent_outputs(
            &self,
            _addresses: &[TransparentLockHash],
            _start_height: ZinderBlockHeight,
            _at_epoch: Option<ChainEpochPin>,
        ) -> Result<TransparentAddressUnspentOutputsStream, IndexerError> {
            Err(unused_read())
        }
        async fn standard_fee(&self) -> Result<StandardFee, IndexerError> {
            Err(unused_read())
        }
        async fn chain_events_with_filter(
            &self,
            _start: ZinderEventStreamStart<ChainEventCursor>,
            _family: ChainEventStreamFamily,
            _filter: Vec<String>,
        ) -> Result<ChainEventStream, IndexerError> {
            Err(unused_read())
        }
        async fn server_info(&self) -> Result<ServerInfo, IndexerError> {
            Err(unused_read())
        }
        async fn chain_value_pools_at_tip(&self) -> Result<ChainValuePoolsAtTip, IndexerError> {
            Err(unused_read())
        }
        async fn broadcast_transaction(
            &self,
            _raw_transaction: RawTransactionBytes,
        ) -> Result<TransactionBroadcastOutcome, IndexerError> {
            Err(unused_read())
        }
        async fn chain_events_for_family(
            &self,
            _start: ZinderEventStreamStart<ChainEventCursor>,
            _family: ChainEventStreamFamily,
        ) -> Result<ChainEventStream, IndexerError> {
            Err(unused_read())
        }
        async fn mempool_snapshot(
            &self,
            request: ZinderMempoolSnapshotRequest,
        ) -> Result<ZinderMempoolSnapshotView, IndexerError> {
            self.snapshot_requests.lock().expect("lock").push(request);
            self.snapshot_answers
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or_else(|| Err(unused_read()))
        }
        async fn mempool_events(
            &self,
            start: ZinderEventStreamStart<ZinderMempoolEventCursor>,
        ) -> Result<MempoolEventStream, IndexerError> {
            self.event_starts.lock().expect("lock").push(start);
            let events = self
                .event_answer
                .lock()
                .expect("lock")
                .take()
                .unwrap_or_else(|| Err(unused_read()))?;
            Ok(Box::pin(futures_util::stream::iter(events)))
        }
        async fn is_in_mempool(
            &self,
            _transaction_id: TransactionId,
        ) -> Result<bool, IndexerError> {
            Err(unused_read())
        }
    }

    fn mempool_capabilities() -> Vec<Capability> {
        vec![Capability::MempoolSnapshot, Capability::MempoolEvents]
    }

    fn source_over(
        index: ScriptedMempoolIndex,
        capabilities: Vec<Capability>,
    ) -> (ZinderChainSource, Arc<ScriptedMempoolIndex>) {
        let index = Arc::new(index);
        let source = ZinderChainSource {
            inner: Arc::clone(&index) as Arc<dyn ChainIndex>,
            #[cfg(feature = "zinder-history-proofs")]
            history_anchor: None,
            #[cfg(feature = "zinder-history-proofs")]
            is_scan_authenticated: false,
            network: Network::regtest(),
            capabilities: Arc::new(tokio::sync::OnceCell::from(
                capabilities.into_iter().collect::<ZinderCapabilitySet>(),
            )),
        };
        (source, index)
    }

    fn zinder_epoch(network: ZinderNetwork, visible_tip_height: u32) -> ZinderChainEpoch {
        ZinderChainEpoch {
            id: ZinderChainEpochId::new(7),
            network,
            visible_tip_height: ZinderBlockHeight::new(visible_tip_height),
            visible_tip_hash: ZinderBlockHash::from_bytes([0xaa; 32]),
            settled_tip_height: ZinderBlockHeight::new(visible_tip_height - 1),
            settled_tip_hash: ZinderBlockHash::from_bytes([0xbb; 32]),
            artifact_schema_version: ArtifactSchemaVersion::new(1),
            tip_metadata: ChainTipMetadata::default(),
            created_at: UnixTimestampMillis::new(0),
        }
    }

    /// Internal-order transaction ID whose first and last bytes differ, so a reversed copy
    /// cannot pass for it.
    fn internal_tx_id_bytes(marker: u8) -> [u8; 32] {
        let mut bytes = [0; 32];
        bytes[0] = marker;
        bytes[31] = 0xff;
        bytes
    }

    fn zinder_entry(marker: u8, network: ZinderNetwork) -> ZinderMempoolEntry {
        ZinderMempoolEntry::new(
            TransactionId::from_bytes(internal_tx_id_bytes(marker)),
            None,
            RawTransactionBytes::new(vec![0x05, 0x00, marker]),
            CompactTransactionData::default(),
            MempoolObservation {
                first_seen_unix_millis: UnixTimestampMillis::new(1),
                first_seen_chain_epoch: zinder_epoch(network, OBSERVED_TIP_HEIGHT),
            },
        )
        .expect("an entry without transparent outputs builds")
    }

    fn snapshot_view(
        entries: Vec<ZinderMempoolEntry>,
        events_resume_cursor: Option<&[u8]>,
        next_cursor: Option<&[u8]>,
    ) -> ZinderMempoolSnapshotView {
        let chain_epoch = zinder_epoch(ZinderNetwork::ZcashRegtest, VISIBLE_TIP_HEIGHT);
        ZinderMempoolSnapshotView {
            chain_epoch,
            source_tip: ZinderBlockId::new(
                chain_epoch.visible_tip_height,
                chain_epoch.visible_tip_hash,
            ),
            events_resume_cursor: events_resume_cursor.map(ZinderMempoolEventCursor::from_bytes),
            snapshot_age_millis: 250,
            entries,
            next_cursor: next_cursor.map(ZinderMempoolSnapshotCursor::from_bytes),
        }
    }

    fn page_entry_count(count: u32) -> NonZeroU32 {
        NonZeroU32::new(count).expect("nonzero page size")
    }

    fn remote_failure(reason: ErrorReason, retry_policy: RetryPolicy) -> IndexerError {
        IndexerError::RemoteFailure {
            reason,
            message: "scripted".to_owned(),
            retry_policy,
        }
    }

    fn event(
        sequence: u64,
        cursor: &[u8],
        event: ZinderMempoolEvent,
    ) -> ZinderMempoolEventEnvelope {
        ZinderMempoolEventEnvelope {
            cursor: ZinderMempoolEventCursor::from_bytes(cursor),
            event_sequence: sequence,
            source_observed_unix_millis: 1,
            event,
        }
    }

    fn added(marker: u8, network: ZinderNetwork) -> ZinderMempoolEvent {
        ZinderMempoolEvent::Added {
            entry: zinder_entry(marker, network),
        }
    }

    fn invalidated(marker: u8, reason: ZinderMempoolEvictionReason) -> ZinderMempoolEvent {
        ZinderMempoolEvent::Invalidated {
            transaction_id: TransactionId::from_bytes(internal_tx_id_bytes(marker)),
            reason,
        }
    }

    #[tokio::test]
    async fn snapshot_walk_maps_every_page_and_subscribes_from_its_resume_cursor() {
        let (source, index) = source_over(
            ScriptedMempoolIndex::with_snapshot_pages([
                Ok(snapshot_view(
                    vec![
                        zinder_entry(1, ZinderNetwork::ZcashRegtest),
                        zinder_entry(2, ZinderNetwork::ZcashRegtest),
                    ],
                    Some(b"anchor"),
                    Some(b"page-2"),
                )),
                Ok(snapshot_view(
                    vec![zinder_entry(3, ZinderNetwork::ZcashRegtest)],
                    Some(b"anchor"),
                    None,
                )),
            ]),
            mempool_capabilities(),
        );

        let first = source
            .mempool_snapshot(MempoolSnapshotRequest::first_page(page_entry_count(2)))
            .await
            .expect("first page maps");
        let transaction = &first.transactions()[0];
        assert_eq!(transaction.network(), Network::regtest());
        assert_eq!(transaction.tx_id().as_bytes(), &internal_tx_id_bytes(1));
        assert!(transaction.tx_id().to_string().starts_with("ff"));
        assert_eq!(transaction.raw_tx_bytes(), &[0x05, 0x00, 1]);
        assert_eq!(
            transaction.observed_at_height(),
            BlockHeight::from(OBSERVED_TIP_HEIGHT)
        );
        assert_eq!(
            first.chain_epoch().visible_tip().height,
            BlockHeight::from(VISIBLE_TIP_HEIGHT)
        );
        assert_eq!(first.snapshot_age_ms(), 250);

        let second_request = first.next_page_request().expect("first page continues");
        let last = source
            .mempool_snapshot(second_request)
            .await
            .expect("last page maps");
        assert_eq!(last.transactions().len(), 1);
        assert!(last.next_page_request().is_none());
        assert_eq!(
            last.event_stream_start(),
            MempoolEventStreamStart::AfterCursor(MempoolEventCursor::from_bytes(
                Network::regtest(),
                b"anchor".to_vec()
            ))
        );

        let requests = index.snapshot_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].max_entries, 2);
        assert_eq!(requests[0].from_cursor, None);
        assert_eq!(requests[1].max_entries, 2);
        assert_eq!(
            requests[1].from_cursor,
            Some(ZinderMempoolSnapshotCursor::from_bytes(b"page-2".to_vec()))
        );
    }

    #[tokio::test]
    async fn snapshot_rejects_a_page_above_the_requested_size() {
        let (source, _index) = source_over(
            ScriptedMempoolIndex::with_snapshot_pages([Ok(snapshot_view(
                vec![
                    zinder_entry(1, ZinderNetwork::ZcashRegtest),
                    zinder_entry(2, ZinderNetwork::ZcashRegtest),
                ],
                None,
                None,
            ))]),
            mempool_capabilities(),
        );
        let error = source
            .mempool_snapshot(MempoolSnapshotRequest::first_page(page_entry_count(1)))
            .await
            .expect_err("an oversized page fails closed");
        assert!(matches!(
            error,
            ChainSourceError::MalformedMempoolSnapshot { .. }
        ));
        assert_eq!(error.posture(), FailurePosture::RequiresOperator);
    }

    #[tokio::test]
    async fn snapshot_rejects_a_resume_cursor_that_changes_within_one_walk() {
        let (source, _index) = source_over(
            ScriptedMempoolIndex::with_snapshot_pages([
                Ok(snapshot_view(
                    vec![zinder_entry(1, ZinderNetwork::ZcashRegtest)],
                    Some(b"anchor"),
                    Some(b"page-2"),
                )),
                Ok(snapshot_view(
                    vec![zinder_entry(2, ZinderNetwork::ZcashRegtest)],
                    Some(b"later-anchor"),
                    None,
                )),
            ]),
            mempool_capabilities(),
        );
        let first = source
            .mempool_snapshot(MempoolSnapshotRequest::first_page(page_entry_count(1)))
            .await
            .expect("first page maps");
        let error = source
            .mempool_snapshot(first.next_page_request().expect("first page continues"))
            .await
            .expect_err("a moved anchor fails closed");
        assert!(matches!(
            error,
            ChainSourceError::MalformedMempoolSnapshot { .. }
        ));
    }

    #[tokio::test]
    async fn snapshot_decoder_failure_has_the_same_posture_as_an_invalid_page() {
        let (source, _) = source_over(
            ScriptedMempoolIndex::with_snapshot_pages([Err(IndexerError::MalformedResponse {
                field: "source_tip",
                reason: "does not match chain_view.chain_epoch.visible_tip".to_owned(),
            })]),
            mempool_capabilities(),
        );
        let error = source
            .mempool_snapshot(MempoolSnapshotRequest::first_page(page_entry_count(1)))
            .await
            .expect_err("the client rejected a mismatched tip");
        assert_eq!(error.posture(), FailurePosture::RequiresOperator);
        assert!(matches!(
            error,
            ChainSourceError::MalformedMempoolSnapshot { .. }
        ));
    }

    #[tokio::test]
    async fn a_foreign_cursor_never_reaches_the_endpoint() {
        let (source, _) = source_over(
            ScriptedMempoolIndex::with_snapshot_pages([Ok(snapshot_view(
                vec![zinder_entry(1, ZinderNetwork::ZcashRegtest)],
                Some(b"anchor"),
                Some(b"page-2"),
            ))]),
            mempool_capabilities(),
        );
        let first = source
            .mempool_snapshot(MempoolSnapshotRequest::first_page(page_entry_count(1)))
            .await
            .expect("first page");
        let (mut foreign, index) = source_over(ScriptedMempoolIndex::default(), Vec::new());
        foreign.network = Network::Testnet;
        assert!(matches!(
            foreign
                .mempool_snapshot(first.next_page_request().expect("next page"))
                .await,
            Err(ChainSourceError::NetworkMismatch {
                chain_source_network: Network::Testnet,
                ..
            })
        ));
        assert!(matches!(
            foreign
                .mempool_event_envelopes(first.event_stream_start())
                .await,
            Err(ChainSourceError::NetworkMismatch {
                chain_source_network: Network::Testnet,
                ..
            })
        ));
        assert_eq!(index.snapshot_requests().len(), 0);
        assert_eq!(index.event_starts().len(), 0);
    }

    #[tokio::test]
    async fn cursor_budgets_end_a_session_after_delivering_the_resume_cursor() {
        for (max_events, max_bytes) in [(2, 100), (100, 4), (100, 3)] {
            let entries =
                [b"c1", b"c2", b"c3"]
                    .into_iter()
                    .zip(1_u64..)
                    .map(|(cursor, sequence)| {
                        Ok(event(
                            sequence,
                            cursor,
                            invalidated(1, ZinderMempoolEvictionReason::Expired),
                        ))
                    });
            let envelopes = bounded_event_stream(
                Box::pin(futures_util::stream::iter(entries)),
                Network::regtest(),
                max_events,
                max_bytes,
            )
            .try_collect::<Vec<_>>()
            .await
            .expect("bounded session ends cleanly");
            assert_eq!(envelopes.len(), 2);
            let start = MempoolEventStreamStart::AfterCursor(envelopes[1].cursor.clone());
            let (source, index) = source_over(
                ScriptedMempoolIndex::with_events(Ok(vec![Ok(event(
                    3,
                    b"c3",
                    invalidated(1, ZinderMempoolEvictionReason::Expired),
                ))])),
                mempool_capabilities(),
            );
            let mut resumed = source
                .mempool_event_envelopes(start)
                .await
                .expect("resumable");
            assert_eq!(
                index.event_starts(),
                vec![ZinderEventStreamStart::AfterCursor(
                    ZinderMempoolEventCursor::from_bytes(b"c2".to_vec())
                )]
            );
            assert_eq!(
                resumed
                    .try_next()
                    .await
                    .expect("no error")
                    .expect("next event")
                    .event_sequence,
                3
            );
        }
    }

    #[tokio::test]
    async fn snapshot_rejects_a_source_tip_other_than_the_visible_tip() {
        let mut view = snapshot_view(Vec::new(), None, None);
        view.source_tip = ZinderBlockId::new(
            ZinderBlockHeight::new(VISIBLE_TIP_HEIGHT),
            ZinderBlockHash::from_bytes([0xcc; 32]),
        );
        let (source, _index) = source_over(
            ScriptedMempoolIndex::with_snapshot_pages([Ok(view)]),
            mempool_capabilities(),
        );
        assert!(matches!(
            source
                .mempool_snapshot(MempoolSnapshotRequest::first_page(page_entry_count(1)))
                .await,
            Err(ChainSourceError::MalformedMempoolSnapshot { .. })
        ));
    }

    #[tokio::test]
    async fn snapshot_rejects_another_network_in_the_page_or_an_entry() {
        let mut mainnet_page = snapshot_view(Vec::new(), None, None);
        mainnet_page.chain_epoch = zinder_epoch(ZinderNetwork::ZcashMainnet, VISIBLE_TIP_HEIGHT);
        let mainnet_entry = snapshot_view(
            vec![zinder_entry(1, ZinderNetwork::ZcashMainnet)],
            None,
            None,
        );
        let (source, _index) = source_over(
            ScriptedMempoolIndex::with_snapshot_pages([Ok(mainnet_page), Ok(mainnet_entry)]),
            mempool_capabilities(),
        );
        for _ in 0..2 {
            let error = source
                .mempool_snapshot(MempoolSnapshotRequest::first_page(page_entry_count(1)))
                .await
                .expect_err("another network fails closed");
            assert!(matches!(error, ChainSourceError::NetworkMismatch { .. }));
        }
    }

    #[tokio::test]
    async fn mempool_reads_require_their_own_capabilities() {
        let (source, index) = source_over(ScriptedMempoolIndex::default(), Vec::new());
        let snapshot_error = source
            .mempool_snapshot(MempoolSnapshotRequest::first_page(page_entry_count(1)))
            .await
            .expect_err("snapshot requires its capability");
        assert!(matches!(
            &snapshot_error,
            ChainSourceError::CapabilitiesUnavailable { capabilities }
                if capabilities == &[Capability::MempoolSnapshot.as_str().to_owned()]
        ));
        assert_eq!(snapshot_error.posture(), FailurePosture::RequiresOperator);
        let Err(events_error) = source
            .mempool_event_envelopes(MempoolEventStreamStart::EarliestRetained)
            .await
        else {
            unreachable!("events require their capability")
        };
        assert!(matches!(
            &events_error,
            ChainSourceError::CapabilitiesUnavailable { capabilities }
                if capabilities == &[Capability::MempoolEvents.as_str().to_owned()]
        ));
        assert_eq!(index.snapshot_requests(), Vec::new());
        assert_eq!(index.event_starts(), Vec::new());
    }

    #[tokio::test]
    async fn expired_snapshot_cursor_directs_a_fresh_snapshot() {
        let (source, _index) = source_over(
            ScriptedMempoolIndex::with_snapshot_pages([Err(remote_failure(
                ErrorReason::SnapshotPageCursorExpired,
                RetryPolicy::RefreshMempoolSnapshot,
            ))]),
            mempool_capabilities(),
        );
        let error = source
            .mempool_snapshot(MempoolSnapshotRequest::first_page(page_entry_count(1)))
            .await
            .expect_err("expired cursor fails");
        assert!(matches!(error, ChainSourceError::MempoolCursorExpired));
        assert_eq!(error.posture(), FailurePosture::Restartable);
    }

    #[test]
    fn mempool_errors_map_to_their_recoveries() {
        for (reason, retry_policy) in [
            (
                ErrorReason::MempoolEventCursorExpired,
                RetryPolicy::RefreshMempoolSnapshot,
            ),
            (
                ErrorReason::SnapshotPageCursorExpired,
                RetryPolicy::RefreshMempoolSnapshot,
            ),
        ] {
            assert!(matches!(
                map_mempool_error(remote_failure(reason, retry_policy)),
                ChainSourceError::MempoolCursorExpired
            ));
        }
        let invalid = map_mempool_error(remote_failure(
            ErrorReason::SnapshotPageCursorInvalid,
            RetryPolicy::ClientError,
        ));
        assert!(matches!(invalid, ChainSourceError::MempoolCursorInvalid));
        assert_eq!(invalid.posture(), FailurePosture::NotRetryable);
        assert!(matches!(
            map_mempool_error(IndexerError::ChainEpochPinUnavailable),
            ChainSourceError::ChainEpochPinUnavailable
        ));
        let node_down = map_mempool_error(remote_failure(
            ErrorReason::NodeUnavailable,
            RetryPolicy::RetryWithBackoff,
        ));
        assert!(matches!(node_down, ChainSourceError::Indexer(_)));
        assert_eq!(node_down.posture(), FailurePosture::Retryable);
    }

    fn envelope(sequence: u64, cursor: &[u8], event: MempoolEvent) -> MempoolEventEnvelope {
        MempoolEventEnvelope::new(
            MempoolEventCursor::from_bytes(Network::regtest(), cursor),
            sequence,
            event,
        )
    }

    #[tokio::test]
    async fn event_stream_maps_every_event_after_the_resume_cursor() {
        let mined = ZinderMempoolEvent::Mined {
            transaction_id: TransactionId::from_bytes(internal_tx_id_bytes(1)),
            mined_height: ZinderBlockHeight::new(101),
            block_hash: ZinderBlockHash::from_bytes([0xdd; 32]),
        };
        let (source, index) = source_over(
            ScriptedMempoolIndex::with_events(Ok(vec![
                Ok(event(4, b"c4", added(1, ZinderNetwork::ZcashRegtest))),
                Ok(event(
                    5,
                    b"c5",
                    invalidated(2, ZinderMempoolEvictionReason::Conflict),
                )),
                Ok(event(
                    7,
                    b"c7",
                    invalidated(3, ZinderMempoolEvictionReason::Unknown),
                )),
                Ok(event(8, b"c8", mined)),
            ])),
            mempool_capabilities(),
        );
        let start = MempoolEventStreamStart::AfterCursor(MempoolEventCursor::from_bytes(
            Network::regtest(),
            b"anchor".to_vec(),
        ));
        let envelopes = source
            .mempool_event_envelopes(start)
            .await
            .expect("stream opens")
            .try_collect::<Vec<_>>()
            .await
            .expect("every event maps");

        assert_eq!(
            index.event_starts(),
            vec![ZinderEventStreamStart::AfterCursor(
                ZinderMempoolEventCursor::from_bytes(b"anchor".to_vec())
            )]
        );
        let invalidated = |marker, reason| MempoolEvent::Invalidated {
            network: Network::regtest(),
            tx_id: TxId::from_bytes(internal_tx_id_bytes(marker)),
            reason,
        };
        let added_transaction = MempoolTransaction::new(
            Network::regtest(),
            TxId::from_bytes(internal_tx_id_bytes(1)),
            vec![0x05, 0x00, 1],
            BlockHeight::from(OBSERVED_TIP_HEIGHT),
        );
        let mined_block = BlockId {
            height: BlockHeight::from(101),
            hash: BlockHash::from_bytes([0xdd; 32]),
        };
        assert_eq!(
            envelopes,
            vec![
                envelope(
                    4,
                    b"c4",
                    MempoolEvent::Added {
                        transaction: added_transaction
                    }
                ),
                envelope(5, b"c5", invalidated(2, MempoolEvictionReason::Conflict)),
                envelope(7, b"c7", invalidated(3, MempoolEvictionReason::Unknown)),
                envelope(
                    8,
                    b"c8",
                    MempoolEvent::Mined {
                        network: Network::regtest(),
                        tx_id: TxId::from_bytes(internal_tx_id_bytes(1)),
                        mined_block,
                    }
                ),
            ]
        );
    }

    #[tokio::test]
    async fn event_stream_ends_after_its_first_error() {
        let (source, _index) = source_over(
            ScriptedMempoolIndex::with_events(Ok(vec![
                Ok(event(
                    1,
                    b"c1",
                    invalidated(1, ZinderMempoolEvictionReason::Expired),
                )),
                Err(remote_failure(
                    ErrorReason::MempoolEventCursorExpired,
                    RetryPolicy::RefreshMempoolSnapshot,
                )),
                Ok(event(
                    2,
                    b"c2",
                    invalidated(2, ZinderMempoolEvictionReason::Expired),
                )),
            ])),
            mempool_capabilities(),
        );
        let envelopes = source
            .mempool_event_envelopes(MempoolEventStreamStart::EarliestRetained)
            .await
            .expect("stream opens")
            .collect::<Vec<_>>()
            .await;
        assert_eq!(envelopes.len(), 2);
        assert!(envelopes[0].is_ok());
        assert!(matches!(
            envelopes[1],
            Err(ChainSourceError::MempoolCursorExpired)
        ));
    }

    #[tokio::test]
    async fn event_stream_fails_closed_on_an_entry_from_another_network() {
        let (source, _index) = source_over(
            ScriptedMempoolIndex::with_events(Ok(vec![
                Ok(event(1, b"c1", added(1, ZinderNetwork::ZcashTestnet))),
                Ok(event(2, b"c2", added(2, ZinderNetwork::ZcashRegtest))),
            ])),
            mempool_capabilities(),
        );
        let envelopes = source
            .mempool_event_envelopes(MempoolEventStreamStart::EarliestRetained)
            .await
            .expect("stream opens")
            .collect::<Vec<_>>()
            .await;
        assert_eq!(envelopes.len(), 1);
        assert!(matches!(
            envelopes[0],
            Err(ChainSourceError::NetworkMismatch { .. })
        ));
    }

    #[tokio::test]
    async fn event_stream_open_maps_an_expired_cursor() {
        let (source, index) = source_over(
            ScriptedMempoolIndex::with_events(Err(remote_failure(
                ErrorReason::MempoolEventCursorExpired,
                RetryPolicy::RefreshMempoolSnapshot,
            ))),
            mempool_capabilities(),
        );
        let Err(error) = source
            .mempool_event_envelopes(MempoolEventStreamStart::EarliestRetained)
            .await
        else {
            unreachable!("an expired cursor refuses the subscription")
        };
        assert!(matches!(error, ChainSourceError::MempoolCursorExpired));
        assert_eq!(
            index.event_starts(),
            vec![ZinderEventStreamStart::EarliestRetained]
        );
    }

    #[test]
    fn eviction_reasons_keep_their_classification() {
        for (zinder_reason, reason) in [
            (
                ZinderMempoolEvictionReason::Conflict,
                MempoolEvictionReason::Conflict,
            ),
            (
                ZinderMempoolEvictionReason::Expired,
                MempoolEvictionReason::Expired,
            ),
            (
                ZinderMempoolEvictionReason::LowFee,
                MempoolEvictionReason::LowFee,
            ),
            (
                ZinderMempoolEvictionReason::NodeRejected,
                MempoolEvictionReason::NodeRejected,
            ),
            (
                ZinderMempoolEvictionReason::Unknown,
                MempoolEvictionReason::Unknown,
            ),
        ] {
            assert_eq!(translate_eviction_reason(zinder_reason), reason);
        }
    }

    #[test]
    fn zinder_chain_source_is_a_mempool_source_and_a_chain_source() {
        fn as_chain_source(source: &dyn MempoolSource) -> &dyn ChainSource {
            source
        }
        let (source, _index) = source_over(ScriptedMempoolIndex::default(), Vec::new());
        assert_eq!(as_chain_source(&source).network(), Network::regtest());
    }
}
