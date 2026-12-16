//! Contract of [`ZinderChainSource::with_history_anchor`] against an in-memory Zinder index.
//!
//! The fake index records every tree-state read, so these tests check which read the
//! source makes, under which pin, and with which capabilities, without a network.

#![cfg(feature = "zinder-history-proofs")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use zally_chain::{
    BlockHeightRange, BlockId, ChainEpoch, ChainSource, ChainSourceError, FailurePosture,
    ZinderChainSource,
};
use zally_core::{BlockHash, BlockHeight, Network};
use zinder_client::{
    BlockBlobArtifact, BlockHeader, BlockHeightRange as ZinderBlockHeightRange, BlockSelector,
    Capability, ChainEpochPin, ChainEventCursor, ChainEventStream, ChainEventStreamFamily,
    ChainIndex, ChainValuePoolsAtTip, CompactBlock, CompactBlockNullifiers, CompactRangeQuery,
    ErrorReason, EventStreamStart, HistoryAnchor, IndexStream, IndexerError, MempoolEventCursor,
    MempoolEventStream, MempoolSnapshotRequest, MempoolSnapshotView, NetworkUpgradeActivations,
    RawTransactionBytes, RetryPolicy, ServerInfo, StandardFee, SubtreeRootArtifact,
    SubtreeRootRange, TransactionBroadcastOutcome, TransactionId, TransparentAddressBalance,
    TransparentAddressTxIdsQuery, TransparentAddressTxIdsStream,
    TransparentAddressUnspentOutputsQuery, TransparentAddressUnspentOutputsStream,
    TransparentLockHash, TransparentOutPoint, TransparentOutpointSpendStatuses, TreeStateArtifact,
    TxStatus, VerifiedTreeState,
};
use zinder_core::{
    ArtifactSchemaVersion, BlockHash as ZinderBlockHash, BlockHeight as ZinderBlockHeight,
    BlockId as ZinderBlockId, ChainEpoch as ZinderChainEpoch, ChainEpochId, ChainTipMetadata,
    Network as ZinderNetwork, UnixTimestampMillis,
};

const VISIBLE_TIP_HEIGHT: u32 = 120;
const ANCHOR_HEIGHT: u32 = 100;
const BIRTHDAY_STATE_HEIGHT: u32 = 60;
const SCAN_END_HEIGHT: u32 = 70;

/// The capabilities a wallet birthday reads through a source with a history anchor. A
/// Zinder reader that serves only `ChainIndex` advertises them without any wallet index.
const BIRTHDAY_CAPABILITIES: [Capability; 6] = [
    Capability::VisibleTipBlock,
    Capability::CompactBlockRange,
    Capability::CompactBlockIronwood,
    Capability::HistoryProof,
    Capability::TreeState,
    Capability::VisibleTipPin,
];

/// What an unanchored source needs before it reads any tree state.
const SYNC_CAPABILITIES: [Capability; 11] = [
    Capability::ServerInfo,
    Capability::VisibleTipPin,
    Capability::VisibleTipBlock,
    Capability::SettledTipBlock,
    Capability::CompactBlockRange,
    Capability::CompactBlockIronwood,
    Capability::TreeState,
    Capability::SubtreeRoots,
    Capability::SubtreeRootsIronwood,
    Capability::TransparentAddressUnspentOutputs,
    Capability::ChainEvents,
];

#[tokio::test]
async fn birthday_setup_needs_no_wallet_index_or_chain_events() -> Result<(), ChainSourceError> {
    let index = Arc::new(FakeChainIndex::serving(
        &BIRTHDAY_CAPABILITIES,
        tree_state_rejected,
    ));
    let chain = index.chain_source();

    assert!(matches!(
        chain.current_epoch().await,
        Err(ChainSourceError::CapabilitiesUnavailable { capabilities })
            if capabilities.contains(&Capability::ChainEvents.as_str().to_owned())
                && capabilities
                    .contains(&Capability::TransparentAddressUnspentOutputs.as_str().to_owned())
    ));

    assert_eq!(chain.history_anchor(), None);
    let anchored = chain.with_history_anchor(trusted_anchor())?;
    assert_eq!(anchored.history_anchor(), Some(trusted_anchor()));
    let chain_epoch = anchored.current_epoch().await?;
    assert_eq!(
        chain_epoch.visible_tip().height.as_u32(),
        VISIBLE_TIP_HEIGHT
    );

    let through_anchor = BlockHeightRange::new(
        BlockHeight::from(BIRTHDAY_STATE_HEIGHT + 1),
        BlockHeight::from(ANCHOR_HEIGHT),
    )
    .ok_or(ChainSourceError::UnsupportedResponse {
        response: "test anchor range",
    })?;
    assert!(matches!(
        anchored.compact_blocks(chain_epoch, through_anchor).await,
        Err(ChainSourceError::HistoryAnchorNotAbove { block_height, anchor_height })
            if block_height == anchor_height && block_height.as_u32() == ANCHOR_HEIGHT
    ));
    Ok(())
}

#[tokio::test]
async fn setup_checks_compact_support_but_a_proven_read_can_stand_alone()
-> Result<(), ChainSourceError> {
    let index = Arc::new(FakeChainIndex::serving(
        &[
            Capability::VisibleTipBlock,
            Capability::HistoryProof,
            Capability::TreeState,
            Capability::VisibleTipPin,
        ],
        tree_state_rejected,
    ));
    let chain = index.chain_source().with_history_anchor(trusted_anchor())?;
    assert!(matches!(
        chain.current_epoch().await,
        Err(ChainSourceError::CapabilitiesUnavailable { capabilities })
            if capabilities == [Capability::CompactBlockRange.as_str(), Capability::CompactBlockIronwood.as_str()]
    ));
    assert_eq!(index.verified_reads(), []);
    assert!(matches!(
        chain
            .verified_tree_state_at(BlockHeight::from(BIRTHDAY_STATE_HEIGHT), trusted_anchor())
            .await,
        Err(ChainSourceError::Indexer(
            IndexerError::TreeStateVerificationFailed { .. }
        ))
    ));
    assert_eq!(index.verified_reads().len(), 1);
    Ok(())
}

#[tokio::test]
async fn tree_state_is_read_only_through_a_proof_under_the_wallet_epoch()
-> Result<(), ChainSourceError> {
    let index = Arc::new(FakeChainIndex::serving(
        &BIRTHDAY_CAPABILITIES,
        tree_state_rejected,
    ));
    let anchored = index.chain_source().with_history_anchor(trusted_anchor())?;
    let chain_epoch = anchored.current_epoch().await?;

    let rejected = anchored
        .tree_state_at(chain_epoch, BlockHeight::from(BIRTHDAY_STATE_HEIGHT))
        .await;
    assert!(matches!(
        &rejected,
        Err(error @ ChainSourceError::Indexer(IndexerError::TreeStateVerificationFailed { .. }))
            if error.posture() == FailurePosture::RequiresOperator
    ));

    assert_eq!(
        index.verified_reads(),
        vec![VerifiedRead {
            height: ZinderBlockHeight::new(BIRTHDAY_STATE_HEIGHT),
            anchor: zinder_anchor(),
            at_epoch: Some(wallet_pin(chain_epoch)),
        }]
    );
    assert_eq!(index.unverified_tree_state_reads(), 0);
    Ok(())
}

#[tokio::test]
async fn equal_boundaries_use_a_single_pinned_read() -> Result<(), ChainSourceError> {
    let index = Arc::new(FakeChainIndex::serving(
        &BIRTHDAY_CAPABILITIES,
        tree_state_rejected,
    ));
    let chain = index.chain_source().with_history_anchor(trusted_anchor())?;
    let epoch = chain.current_epoch().await?;
    let height = BlockHeight::from(BIRTHDAY_STATE_HEIGHT);
    let response = chain.scan_boundary_states(epoch, height, height).await;
    assert!(matches!(
        response,
        Err(ChainSourceError::Indexer(
            IndexerError::TreeStateVerificationFailed { .. }
        ))
    ));
    assert_eq!(
        index.verified_reads(),
        [VerifiedRead {
            height: ZinderBlockHeight::new(BIRTHDAY_STATE_HEIGHT),
            anchor: zinder_anchor(),
            at_epoch: Some(wallet_pin(epoch)),
        }]
    );
    assert_eq!(index.batch_reads(), []);
    assert_eq!(index.unverified_tree_state_reads(), 0);
    Ok(())
}

#[tokio::test]
async fn scan_boundaries_share_one_proof_under_the_wallet_epoch() -> Result<(), ChainSourceError> {
    let index = Arc::new(FakeChainIndex::serving(
        &BIRTHDAY_CAPABILITIES,
        tree_state_rejected,
    ));
    let anchored = index.chain_source().with_history_anchor(trusted_anchor())?;
    let chain_epoch = anchored.current_epoch().await?;

    let rejected = anchored
        .scan_boundary_states(
            chain_epoch,
            BlockHeight::from(BIRTHDAY_STATE_HEIGHT),
            BlockHeight::from(SCAN_END_HEIGHT),
        )
        .await;
    assert!(matches!(
        &rejected,
        Err(error @ ChainSourceError::Indexer(IndexerError::TreeStateVerificationFailed { .. }))
            if error.posture() == FailurePosture::RequiresOperator
    ));
    assert_eq!(
        index.batch_reads(),
        vec![BatchRead {
            heights: vec![
                ZinderBlockHeight::new(BIRTHDAY_STATE_HEIGHT),
                ZinderBlockHeight::new(SCAN_END_HEIGHT),
            ],
            anchor: zinder_anchor(),
            at_epoch: Some(wallet_pin(chain_epoch)),
        }]
    );
    assert_eq!(index.verified_reads(), []);
    assert_eq!(index.unverified_tree_state_reads(), 0);
    Ok(())
}

#[tokio::test]
async fn scan_boundaries_need_one_proven_state_per_height() -> Result<(), ChainSourceError> {
    let mut answering_no_states =
        FakeChainIndex::serving(&BIRTHDAY_CAPABILITIES, tree_state_rejected);
    answering_no_states.batch_answer = BatchAnswer::States(Vec::new());
    let index = Arc::new(answering_no_states);
    let anchored = index.chain_source().with_history_anchor(trusted_anchor())?;
    let chain_epoch = anchored.current_epoch().await?;

    assert!(matches!(
        anchored
            .scan_boundary_states(
                chain_epoch,
                BlockHeight::from(BIRTHDAY_STATE_HEIGHT),
                BlockHeight::from(SCAN_END_HEIGHT),
            )
            .await,
        Err(ChainSourceError::UnsupportedResponse { .. })
    ));
    assert_eq!(index.batch_reads().len(), 1);
    Ok(())
}

#[tokio::test]
async fn scan_boundaries_at_or_above_the_anchor_are_refused_locally() -> Result<(), ChainSourceError>
{
    let index = Arc::new(FakeChainIndex::serving(
        &BIRTHDAY_CAPABILITIES,
        tree_state_rejected,
    ));
    let anchored = index.chain_source().with_history_anchor(trusted_anchor())?;
    let chain_epoch = anchored.current_epoch().await?;

    for (prior_height, end_height, refused_height) in [
        (BIRTHDAY_STATE_HEIGHT, ANCHOR_HEIGHT, ANCHOR_HEIGHT),
        (ANCHOR_HEIGHT, ANCHOR_HEIGHT + 1, ANCHOR_HEIGHT),
        (ANCHOR_HEIGHT + 1, SCAN_END_HEIGHT, ANCHOR_HEIGHT + 1),
    ] {
        let refused = anchored
            .scan_boundary_states(
                chain_epoch,
                BlockHeight::from(prior_height),
                BlockHeight::from(end_height),
            )
            .await;
        assert!(matches!(
            &refused,
            Err(error @ ChainSourceError::HistoryAnchorNotAbove { block_height, anchor_height })
                if block_height.as_u32() == refused_height
                    && anchor_height.as_u32() == ANCHOR_HEIGHT
                    && error.posture() == FailurePosture::NotRetryable
        ));
    }
    assert_eq!(index.batch_reads(), []);
    assert_eq!(index.unverified_tree_state_reads(), 0);
    Ok(())
}

#[tokio::test]
async fn scan_boundaries_keep_the_recovery_of_each_failure() -> Result<(), ChainSourceError> {
    let unavailable = Arc::new(FakeChainIndex::serving(
        &BIRTHDAY_CAPABILITIES,
        anchor_unavailable,
    ));
    let anchored = unavailable
        .chain_source()
        .with_history_anchor(trusted_anchor())?;
    let chain_epoch = anchored.current_epoch().await?;
    assert!(matches!(
        &anchored
            .scan_boundary_states(
                chain_epoch,
                BlockHeight::from(BIRTHDAY_STATE_HEIGHT),
                BlockHeight::from(SCAN_END_HEIGHT),
            )
            .await,
        Err(error @ ChainSourceError::HistoryAnchorUnavailable { anchor_height, anchor_hash })
            if *anchor_height == trusted_anchor().height
                && *anchor_hash == trusted_anchor().hash
                && error.posture() == FailurePosture::NotRetryable
    ));

    let expiring = Arc::new(FakeChainIndex::serving(&BIRTHDAY_CAPABILITIES, || {
        IndexerError::ChainEpochPinUnavailable
    }));
    let anchored = expiring
        .chain_source()
        .with_history_anchor(trusted_anchor())?;
    let chain_epoch = anchored.current_epoch().await?;
    assert!(matches!(
        &anchored
            .scan_boundary_states(
                chain_epoch,
                BlockHeight::from(BIRTHDAY_STATE_HEIGHT),
                BlockHeight::from(SCAN_END_HEIGHT),
            )
            .await,
        Err(error @ ChainSourceError::ChainEpochPinUnavailable)
            if error.posture() == FailurePosture::Restartable
    ));
    Ok(())
}

#[tokio::test]
async fn scan_boundaries_refuse_an_epoch_from_another_network() -> Result<(), ChainSourceError> {
    let index = Arc::new(FakeChainIndex::serving(
        &BIRTHDAY_CAPABILITIES,
        tree_state_rejected,
    ));
    let anchored = index.chain_source().with_history_anchor(trusted_anchor())?;
    let regtest_epoch = anchored.current_epoch().await?;
    let testnet_epoch = ChainEpoch::new(
        regtest_epoch.id(),
        Network::Testnet,
        regtest_epoch.visible_tip(),
        regtest_epoch.settled_tip(),
    )
    .ok_or(ChainSourceError::UnsupportedResponse {
        response: "test epoch",
    })?;

    assert!(matches!(
        anchored
            .scan_boundary_states(
                testnet_epoch,
                BlockHeight::from(BIRTHDAY_STATE_HEIGHT),
                BlockHeight::from(SCAN_END_HEIGHT),
            )
            .await,
        Err(ChainSourceError::NetworkMismatch { .. })
    ));
    assert_eq!(index.batch_reads(), []);
    Ok(())
}

#[tokio::test]
async fn unanchored_scan_boundaries_read_without_a_proof() -> Result<(), ChainSourceError> {
    let index = Arc::new(FakeChainIndex::serving(
        &SYNC_CAPABILITIES,
        tree_state_rejected,
    ));
    let chain = index.chain_source();
    let chain_epoch = chain.current_epoch().await?;

    assert!(matches!(
        chain
            .scan_boundary_states(
                chain_epoch,
                BlockHeight::from(BIRTHDAY_STATE_HEIGHT),
                BlockHeight::from(SCAN_END_HEIGHT),
            )
            .await,
        Err(ChainSourceError::Indexer(
            IndexerError::FailedPrecondition { .. }
        ))
    ));
    assert_eq!(index.unverified_tree_state_reads(), 1);
    assert_eq!(index.batch_reads(), []);
    assert_eq!(index.verified_reads(), []);
    Ok(())
}

#[tokio::test]
async fn one_off_read_proves_under_the_current_epoch() -> Result<(), ChainSourceError> {
    let index = Arc::new(FakeChainIndex::serving(
        &BIRTHDAY_CAPABILITIES,
        tree_state_rejected,
    ));
    let chain = index.chain_source();

    assert!(
        chain
            .verified_tree_state_at(BlockHeight::from(BIRTHDAY_STATE_HEIGHT), trusted_anchor())
            .await
            .is_err()
    );
    assert_eq!(
        index.verified_reads(),
        vec![VerifiedRead {
            height: ZinderBlockHeight::new(BIRTHDAY_STATE_HEIGHT),
            anchor: zinder_anchor(),
            at_epoch: None,
        }]
    );
    assert_eq!(index.unverified_tree_state_reads(), 0);
    Ok(())
}

#[tokio::test]
async fn anchor_at_or_below_the_requested_height_is_refused_locally() -> Result<(), ChainSourceError>
{
    let index = Arc::new(FakeChainIndex::serving(
        &BIRTHDAY_CAPABILITIES,
        tree_state_rejected,
    ));
    let anchored = index.chain_source().with_history_anchor(trusted_anchor())?;
    let chain_epoch = anchored.current_epoch().await?;

    for block_height in [ANCHOR_HEIGHT, ANCHOR_HEIGHT + 1] {
        let refused = anchored
            .tree_state_at(chain_epoch, BlockHeight::from(block_height))
            .await;
        assert!(matches!(
            &refused,
            Err(error @ ChainSourceError::HistoryAnchorNotAbove { block_height: requested, anchor_height })
                if requested.as_u32() == block_height
                    && anchor_height.as_u32() == ANCHOR_HEIGHT
                    && error.posture() == FailurePosture::NotRetryable
        ));
        assert!(matches!(
            anchored
                .verified_tree_state_at(BlockHeight::from(block_height), trusted_anchor())
                .await,
            Err(ChainSourceError::HistoryAnchorNotAbove { .. })
        ));
    }
    assert_eq!(index.verified_reads(), []);
    assert_eq!(index.unverified_tree_state_reads(), 0);
    Ok(())
}

#[tokio::test]
async fn anchor_the_endpoint_does_not_serve_is_named() -> Result<(), ChainSourceError> {
    let index = Arc::new(FakeChainIndex::serving(
        &BIRTHDAY_CAPABILITIES,
        anchor_unavailable,
    ));
    let anchored = index.chain_source().with_history_anchor(trusted_anchor())?;
    let chain_epoch = anchored.current_epoch().await?;

    let refused = anchored
        .tree_state_at(chain_epoch, BlockHeight::from(BIRTHDAY_STATE_HEIGHT))
        .await;
    assert!(matches!(
        &refused,
        Err(error @ ChainSourceError::HistoryAnchorUnavailable { anchor_height, anchor_hash })
            if *anchor_height == trusted_anchor().height
                && *anchor_hash == trusted_anchor().hash
                && error.posture() == FailurePosture::NotRetryable
    ));
    Ok(())
}

#[tokio::test]
async fn expired_wallet_epoch_restarts_the_birthday_read() -> Result<(), ChainSourceError> {
    let index = Arc::new(FakeChainIndex::serving(&BIRTHDAY_CAPABILITIES, || {
        IndexerError::ChainEpochPinUnavailable
    }));
    let anchored = index.chain_source().with_history_anchor(trusted_anchor())?;
    let chain_epoch = anchored.current_epoch().await?;

    let expired = anchored
        .tree_state_at(chain_epoch, BlockHeight::from(BIRTHDAY_STATE_HEIGHT))
        .await;
    assert!(matches!(
        &expired,
        Err(error @ ChainSourceError::ChainEpochPinUnavailable)
            if error.posture() == FailurePosture::Restartable
    ));
    Ok(())
}

#[tokio::test]
async fn authenticated_scans_require_witnesses_and_never_downgrade_on_pin_loss()
-> Result<(), ChainSourceError> {
    let mut capabilities = BIRTHDAY_CAPABILITIES.to_vec();
    capabilities.push(Capability::CompactBlockScan);
    let limited = Arc::new(FakeChainIndex::serving(&capabilities, tree_state_rejected));
    let source = limited
        .chain_source()
        .with_authenticated_scans(trusted_anchor())?;
    assert!(matches!(source.current_epoch().await,
        Err(ChainSourceError::CapabilitiesUnavailable { capabilities })
            if capabilities == [Capability::CompactBlockWitnesses.as_str().to_owned()]));
    capabilities.push(Capability::CompactBlockWitnesses);
    let index = Arc::new(FakeChainIndex::serving(&capabilities, tree_state_rejected));
    let source = index
        .chain_source()
        .with_authenticated_scans(trusted_anchor())?;
    let epoch = source.current_epoch().await?;
    let range = BlockHeightRange::new(
        BlockHeight::from(BIRTHDAY_STATE_HEIGHT + 1),
        BlockHeight::from(SCAN_END_HEIGHT),
    )
    .ok_or(ChainSourceError::UnsupportedResponse {
        response: "test range",
    })?;
    let dense = BlockHeightRange::new(
        BlockHeight::from(BIRTHDAY_STATE_HEIGHT + 1),
        BlockHeight::from(SCAN_END_HEIGHT - 1),
    )
    .ok_or(ChainSourceError::UnsupportedResponse {
        response: "dense test range",
    })?;
    assert!(matches!(
        source.anchored_scan(epoch, dense).await,
        Err(ChainSourceError::ScanRangeTooLarge)
    ));
    assert!(matches!(
        source.anchored_scan(epoch, range).await,
        Err(ChainSourceError::ChainEpochPinUnavailable)
    ));
    assert!(matches!(
        source.compact_blocks(epoch, range).await,
        Err(ChainSourceError::ChainEpochPinUnavailable)
    ));
    assert_eq!(index.batch_reads(), [] as [BatchRead; 0]);
    assert_eq!(index.unverified_tree_state_reads.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn endpoint_without_history_proofs_is_refused() -> Result<(), ChainSourceError> {
    let without_proofs = [
        Capability::VisibleTipBlock,
        Capability::CompactBlockRange,
        Capability::CompactBlockIronwood,
        Capability::TreeState,
        Capability::VisibleTipPin,
    ];
    let index = Arc::new(FakeChainIndex::serving(
        &without_proofs,
        tree_state_rejected,
    ));
    let anchored = index.chain_source().with_history_anchor(trusted_anchor())?;

    assert!(matches!(
        anchored.current_epoch().await,
        Err(ChainSourceError::CapabilitiesUnavailable { capabilities })
            if capabilities == [Capability::HistoryProof.as_str().to_owned()]
    ));
    assert!(matches!(
        anchored
            .verified_tree_state_at(BlockHeight::from(BIRTHDAY_STATE_HEIGHT), trusted_anchor())
            .await,
        Err(ChainSourceError::CapabilitiesUnavailable { .. })
    ));
    let chain_epoch = regtest_epoch().ok_or(ChainSourceError::UnsupportedResponse {
        response: "test epoch",
    })?;
    assert!(matches!(
        anchored
            .scan_boundary_states(
                chain_epoch,
                BlockHeight::from(BIRTHDAY_STATE_HEIGHT),
                BlockHeight::from(SCAN_END_HEIGHT),
            )
            .await,
        Err(ChainSourceError::CapabilitiesUnavailable { capabilities })
            if capabilities == [Capability::HistoryProof.as_str().to_owned()]
    ));
    assert_eq!(index.verified_reads(), []);
    assert_eq!(index.batch_reads(), []);
    Ok(())
}

#[tokio::test]
async fn endpoint_below_the_contract_revision_is_refused() -> Result<(), ChainSourceError> {
    let mut outdated = FakeChainIndex::serving(&BIRTHDAY_CAPABILITIES, tree_state_rejected);
    outdated.contract_revision = zinder_client::MIN_SUPPORTED_CONTRACT_REVISION - 1;
    let index = Arc::new(outdated);
    let anchored = index.chain_source().with_history_anchor(trusted_anchor())?;

    assert!(matches!(
        anchored.current_epoch().await,
        Err(ChainSourceError::ContractRevisionUnsupported { .. })
    ));
    Ok(())
}

fn mainnet_states(
    checkpoint: BlockId,
) -> Result<Vec<VerifiedTreeState>, Box<dyn std::error::Error>> {
    use prost::Message as _;
    use zinder_proto::{v1::chain::HistoryProofResponse, wire::decode_history_proof};

    let anchor = HistoryAnchor::new(
        ZinderNetwork::ZcashMainnet,
        ZinderBlockId::new(
            ZinderBlockHeight::new(checkpoint.height.as_u32()),
            ZinderBlockHash::from_bytes(*checkpoint.hash.as_bytes()),
        ),
    )?;
    let bytes = include_bytes!("fixtures/history-proof/mainnet-birthday.bin");
    let proof = decode_history_proof(HistoryProofResponse::decode(&bytes[..])?.epochs)?;
    let heights = [1_687_103, 1_687_104].map(ZinderBlockHeight::new);
    let blocks = anchor.verify(&heights, &proof)?;
    let frontiers: [&[u8]; 2] = [
        include_bytes!("fixtures/history-proof/mainnet-birthday.json"),
        include_bytes!("fixtures/history-proof/mainnet-nu5-activation.json"),
    ];
    let mut states = Vec::new();
    for (block, frontier) in blocks.into_iter().zip(frontiers) {
        let id = block.block_id();
        let state = TreeStateArtifact::new(id.height, id.hash, block.block_time(), frontier);
        states.push(VerifiedTreeState::bind(state, block)?);
    }
    Ok(states)
}

#[tokio::test]
async fn scan_boundaries_bind_real_states_across_nu5() -> Result<(), Box<dyn std::error::Error>> {
    let checkpoint = BlockId {
        height: BlockHeight::from(1_687_120),
        hash: BlockHash::from_rpc_hex(
            "0000000000cfe1f0e40f455a959238fa0d067f0105abe278fb6c6fe69edf0576",
        )?,
    };
    let states = mainnet_states(checkpoint)?;
    let epoch = ChainEpoch::new(
        zally_chain::ChainEpochId::new(1),
        Network::Mainnet,
        checkpoint,
        checkpoint,
    )
    .ok_or("invalid Mainnet epoch")?;
    let prior = BlockHeight::from(1_687_103);
    let end = BlockHeight::from(1_687_104);
    let other = BlockId {
        hash: BlockHash::from_bytes([0xa5; 32]),
        ..checkpoint
    };
    for (anchor, swapped) in [(checkpoint, false), (checkpoint, true), (other, false)] {
        let mut answer = states.clone();
        if swapped {
            answer.reverse();
        }
        let mut fake = FakeChainIndex::serving(&BIRTHDAY_CAPABILITIES, tree_state_rejected);
        fake.batch_answer = BatchAnswer::States(answer);
        let index = Arc::new(fake);
        let source = ZinderChainSource::from_chain_index(index.clone(), Network::Mainnet)
            .with_history_anchor(anchor)?;
        let result = source.scan_boundary_states(epoch, prior, end).await;
        if swapped || anchor != checkpoint {
            assert!(matches!(
                result,
                Err(ChainSourceError::UnsupportedResponse { .. })
            ));
        } else {
            let (canopy, nu5) = result?;
            assert_eq!(canopy.height, prior);
            assert_eq!(nu5.height, end);
            assert_eq!(canopy.orchard_final_state_bytes, Vec::<u8>::new());
            assert_eq!(nu5.orchard_final_state_bytes, [0, 0, 0]);
            assert_eq!(
                canopy.block_hash.to_rpc_hex(),
                "000000000162bdf56998ca7703adad22cdce21252f6354c077e82ccf434e761f"
            );
            assert_eq!(
                nu5.block_hash.to_rpc_hex(),
                "0000000000d723156d9b65ffcf4984da7a19675ed7e2f06d9e5d5188af087bf8"
            );
        }
        let reads = index.batch_reads();
        assert_eq!(reads.len(), 1);
        assert!(
            reads
                .iter()
                .all(|read| read.at_epoch == Some(wallet_pin(epoch)))
        );
        assert_eq!(index.verified_reads(), []);
        assert_eq!(index.unverified_tree_state_reads(), 0);
    }
    Ok(())
}

fn trusted_anchor() -> BlockId {
    BlockId {
        height: BlockHeight::from(ANCHOR_HEIGHT),
        hash: BlockHash::from_bytes([0xa5; 32]),
    }
}

fn zinder_anchor() -> ZinderBlockId {
    ZinderBlockId::new(
        ZinderBlockHeight::new(ANCHOR_HEIGHT),
        ZinderBlockHash::from_bytes([0xa5; 32]),
    )
}

/// The fake index's epoch, as a wallet pins it without asking the endpoint.
fn regtest_epoch() -> Option<ChainEpoch> {
    let epoch = FakeChainIndex::epoch();
    ChainEpoch::new(
        zally_chain::ChainEpochId::new(epoch.id.value()),
        Network::regtest(),
        BlockId {
            height: BlockHeight::from(epoch.visible_tip_height.value()),
            hash: BlockHash::from_bytes(epoch.visible_tip_hash.as_bytes()),
        },
        BlockId {
            height: BlockHeight::from(epoch.settled_tip_height.value()),
            hash: BlockHash::from_bytes(epoch.settled_tip_hash.as_bytes()),
        },
    )
}

fn wallet_pin(chain_epoch: ChainEpoch) -> ChainEpochPin {
    ChainEpochPin::new(
        ZinderBlockHeight::new(chain_epoch.visible_tip().height.as_u32()),
        ZinderBlockHash::from_bytes(*chain_epoch.visible_tip().hash.as_bytes()),
    )
}

fn tree_state_rejected() -> IndexerError {
    IndexerError::TreeStateVerificationFailed {
        reason: "Sapling frontier root differs from the history leaf".to_owned(),
    }
}

fn anchor_unavailable() -> IndexerError {
    IndexerError::RemoteFailure {
        reason: ErrorReason::HistoryAnchorUnavailable,
        message: "the history anchor is unavailable in this chain view".to_owned(),
        retry_policy: RetryPolicy::ClientError,
    }
}

fn not_served() -> IndexerError {
    IndexerError::FailedPrecondition {
        reason: "not served by this test index".to_owned(),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VerifiedRead {
    height: ZinderBlockHeight,
    anchor: ZinderBlockId,
    at_epoch: Option<ChainEpochPin>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct BatchRead {
    heights: Vec<ZinderBlockHeight>,
    anchor: ZinderBlockId,
    at_epoch: Option<ChainEpochPin>,
}

/// How the fake answers a batch of verified tree-state reads.
enum BatchAnswer {
    /// Fails the batch with the index's `verified_outcome`.
    VerifiedOutcome,
    States(Vec<VerifiedTreeState>),
}

/// Records the exact reads, anchors, and pins passed by the wallet adapter.
struct FakeChainIndex {
    capabilities: Vec<Capability>,
    contract_revision: u32,
    verified_outcome: fn() -> IndexerError,
    batch_answer: BatchAnswer,
    verified_reads: Mutex<Vec<VerifiedRead>>,
    batch_reads: Mutex<Vec<BatchRead>>,
    unverified_tree_state_reads: AtomicUsize,
}

impl FakeChainIndex {
    fn serving(capabilities: &[Capability], verified_outcome: fn() -> IndexerError) -> Self {
        Self {
            capabilities: capabilities.to_vec(),
            contract_revision: zinder_client::MIN_SUPPORTED_CONTRACT_REVISION,
            verified_outcome,
            batch_answer: BatchAnswer::VerifiedOutcome,
            verified_reads: Mutex::new(Vec::new()),
            batch_reads: Mutex::new(Vec::new()),
            unverified_tree_state_reads: AtomicUsize::new(0),
        }
    }

    fn batch_reads(&self) -> Vec<BatchRead> {
        self.batch_reads
            .lock()
            .map_or_else(|_| Vec::new(), |reads| reads.clone())
    }

    fn chain_source(self: &Arc<Self>) -> ZinderChainSource {
        ZinderChainSource::from_chain_index(
            Arc::clone(self) as Arc<dyn ChainIndex>,
            Network::regtest(),
        )
    }

    fn verified_reads(&self) -> Vec<VerifiedRead> {
        self.verified_reads
            .lock()
            .map_or_else(|_| Vec::new(), |reads| reads.clone())
    }

    fn unverified_tree_state_reads(&self) -> usize {
        self.unverified_tree_state_reads.load(Ordering::SeqCst)
    }

    fn epoch() -> ZinderChainEpoch {
        ZinderChainEpoch {
            id: ChainEpochId::new(7),
            network: ZinderNetwork::ZcashRegtest,
            visible_tip_height: ZinderBlockHeight::new(VISIBLE_TIP_HEIGHT),
            visible_tip_hash: ZinderBlockHash::from_bytes([0x3c; 32]),
            settled_tip_height: ZinderBlockHeight::new(VISIBLE_TIP_HEIGHT - 10),
            settled_tip_hash: ZinderBlockHash::from_bytes([0x2b; 32]),
            artifact_schema_version: ArtifactSchemaVersion::new(1),
            tip_metadata: ChainTipMetadata::default(),
            created_at: UnixTimestampMillis::new(1_700_000_000_000),
        }
    }
}

#[async_trait]
impl ChainIndex for FakeChainIndex {
    async fn current_epoch(&self) -> Result<ZinderChainEpoch, IndexerError> {
        Ok(Self::epoch())
    }

    async fn server_info(&self) -> Result<ServerInfo, IndexerError> {
        let mut descriptor = ServerInfo::new(ZinderNetwork::ZcashRegtest, "fake", "0");
        descriptor.capabilities.clone_from(&self.capabilities);
        descriptor.contract_revision = self.contract_revision;
        Ok(descriptor)
    }

    async fn authenticated_scan(
        &self,
        range: ZinderBlockHeightRange,
        anchor: &HistoryAnchor,
        at_epoch: Option<ChainEpochPin>,
    ) -> Result<zinder_client::AuthenticatedScan, IndexerError> {
        assert_eq!(at_epoch, Some(Self::epoch().pin()));
        assert_eq!(anchor.block(), zinder_anchor());
        assert_eq!(range.start.value(), BIRTHDAY_STATE_HEIGHT + 1);
        if range.end.value() == SCAN_END_HEIGHT - 1 {
            return Err(IndexerError::AuthenticatedScanTooLarge);
        }
        assert_eq!(range.end.value(), SCAN_END_HEIGHT);
        Err(IndexerError::ChainEpochPinUnavailable)
    }

    async fn verified_tree_state_at(
        &self,
        height: ZinderBlockHeight,
        anchor: &HistoryAnchor,
        at_epoch: Option<ChainEpochPin>,
    ) -> Result<VerifiedTreeState, IndexerError> {
        if let Ok(mut reads) = self.verified_reads.lock() {
            reads.push(VerifiedRead {
                height,
                anchor: anchor.block(),
                at_epoch,
            });
        }
        Err((self.verified_outcome)())
    }

    async fn verified_tree_states_at(
        &self,
        heights: &[ZinderBlockHeight],
        anchor: &HistoryAnchor,
        at_epoch: Option<ChainEpochPin>,
    ) -> Result<Vec<VerifiedTreeState>, IndexerError> {
        if let Ok(mut reads) = self.batch_reads.lock() {
            reads.push(BatchRead {
                heights: heights.to_vec(),
                anchor: anchor.block(),
                at_epoch,
            });
        }
        match &self.batch_answer {
            BatchAnswer::VerifiedOutcome => Err((self.verified_outcome)()),
            BatchAnswer::States(states) => Ok(states.clone()),
        }
    }

    async fn tree_state_at(
        &self,
        _height: ZinderBlockHeight,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<TreeStateArtifact, IndexerError> {
        self.unverified_tree_state_reads
            .fetch_add(1, Ordering::SeqCst);
        Err(not_served())
    }

    async fn network_upgrade_activations(&self) -> Result<NetworkUpgradeActivations, IndexerError> {
        Err(not_served())
    }

    async fn visible_tip_block(
        &self,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<ZinderBlockId, IndexerError> {
        Err(not_served())
    }

    async fn settled_tip_block(
        &self,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<ZinderBlockId, IndexerError> {
        Err(not_served())
    }

    async fn block_id_by_selector(
        &self,
        _selector: BlockSelector,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<ZinderBlockId, IndexerError> {
        Err(not_served())
    }

    async fn block_header_by_selector(
        &self,
        _selector: BlockSelector,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<BlockHeader, IndexerError> {
        Err(not_served())
    }

    async fn compact_block_at(
        &self,
        _height: ZinderBlockHeight,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<CompactBlock, IndexerError> {
        Err(not_served())
    }

    async fn compact_blocks_in_range(
        &self,
        _block_range: ZinderBlockHeightRange,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<IndexStream<CompactBlock>, IndexerError> {
        Err(not_served())
    }

    async fn full_block_at(
        &self,
        _height: ZinderBlockHeight,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<BlockBlobArtifact, IndexerError> {
        Err(not_served())
    }

    async fn full_blocks_in_range(
        &self,
        _block_range: ZinderBlockHeightRange,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<IndexStream<BlockBlobArtifact>, IndexerError> {
        Err(not_served())
    }

    async fn latest_tree_state_checkpoint(
        &self,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<TreeStateArtifact, IndexerError> {
        Err(not_served())
    }

    async fn subtree_roots_in_range(
        &self,
        _subtree_root_range: SubtreeRootRange,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<Vec<SubtreeRootArtifact>, IndexerError> {
        Err(not_served())
    }

    async fn transaction_by_id(
        &self,
        _transaction_id: TransactionId,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<TxStatus, IndexerError> {
        Err(not_served())
    }

    async fn scan_compact_nullifiers(
        &self,
        _query: CompactRangeQuery,
    ) -> Result<IndexStream<CompactBlockNullifiers>, IndexerError> {
        Err(not_served())
    }

    async fn transparent_address_balances(
        &self,
        _addresses: &[TransparentLockHash],
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<TransparentAddressBalance, IndexerError> {
        Err(not_served())
    }

    async fn transparent_addresses_unspent_outputs(
        &self,
        _addresses: &[TransparentLockHash],
        _start_height: ZinderBlockHeight,
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<TransparentAddressUnspentOutputsStream, IndexerError> {
        Err(not_served())
    }

    async fn transparent_address_unspent_outputs(
        &self,
        _query: TransparentAddressUnspentOutputsQuery,
    ) -> Result<TransparentAddressUnspentOutputsStream, IndexerError> {
        Err(not_served())
    }

    async fn transparent_address_tx_ids_in_range(
        &self,
        _query: TransparentAddressTxIdsQuery,
    ) -> Result<TransparentAddressTxIdsStream, IndexerError> {
        Err(not_served())
    }

    async fn transparent_outpoint_spend_status(
        &self,
        _outpoints: &[TransparentOutPoint],
        _at_epoch: Option<ChainEpochPin>,
    ) -> Result<TransparentOutpointSpendStatuses, IndexerError> {
        Err(not_served())
    }

    async fn standard_fee(&self) -> Result<StandardFee, IndexerError> {
        Err(not_served())
    }

    async fn chain_value_pools_at_tip(&self) -> Result<ChainValuePoolsAtTip, IndexerError> {
        Err(not_served())
    }

    async fn broadcast_transaction(
        &self,
        _raw_transaction: RawTransactionBytes,
    ) -> Result<TransactionBroadcastOutcome, IndexerError> {
        Err(not_served())
    }

    async fn chain_events_for_family(
        &self,
        _start: EventStreamStart<ChainEventCursor>,
        _family: ChainEventStreamFamily,
    ) -> Result<ChainEventStream, IndexerError> {
        Err(not_served())
    }

    async fn chain_events_with_filter(
        &self,
        _start: EventStreamStart<ChainEventCursor>,
        _family: ChainEventStreamFamily,
        _filter: Vec<String>,
    ) -> Result<ChainEventStream, IndexerError> {
        Err(not_served())
    }

    async fn mempool_snapshot(
        &self,
        _request: MempoolSnapshotRequest,
    ) -> Result<MempoolSnapshotView, IndexerError> {
        Err(not_served())
    }

    async fn mempool_events(
        &self,
        _start: EventStreamStart<MempoolEventCursor>,
    ) -> Result<MempoolEventStream, IndexerError> {
        Err(not_served())
    }

    async fn is_in_mempool(&self, _transaction_id: TransactionId) -> Result<bool, IndexerError> {
        Err(not_served())
    }
}
