//! A mempool snapshot walk keeps its page bound, event anchor, and network on every page, and
//! the mempool vocabulary keeps opaque cursors and transaction bytes out of `Debug` output.

use std::num::NonZeroU32;

use zally_chain::{
    BlockId, ChainEpoch, ChainEpochId, ChainSourceError, FailurePosture, MempoolEventCursor,
    MempoolEventStreamStart, MempoolSnapshotPage, MempoolSnapshotRequest, MempoolTransaction,
};
use zally_core::{BlockHash, BlockHeight, Network, TxId};

const PAGE_SIZE: NonZeroU32 = NonZeroU32::MIN.saturating_add(1);
const OPAQUE_BYTES: [u8; 4] = [0xde, 0xad, 0xbe, 0xef];

fn testnet_epoch() -> Result<ChainEpoch, TestError> {
    let block = |height: u32, fill: u8| BlockId {
        height: BlockHeight::from(height),
        hash: BlockHash::from_bytes([fill; 32]),
    };
    ChainEpoch::new(
        ChainEpochId::new(3),
        Network::Testnet,
        block(120, 0xaa),
        block(110, 0xbb),
    )
    .ok_or(TestError::InconsistentEpoch)
}

fn transaction(network: Network, marker: u8) -> MempoolTransaction {
    MempoolTransaction::new(
        network,
        TxId::from_bytes([marker; 32]),
        OPAQUE_BYTES.to_vec(),
        BlockHeight::from(118),
    )
}

fn anchor() -> MempoolEventCursor {
    MempoolEventCursor::from_bytes(Network::Testnet, OPAQUE_BYTES)
}

fn page(
    chain_epoch: ChainEpoch,
    request: &MempoolSnapshotRequest,
    events_resume_cursor: Option<MempoolEventCursor>,
    transactions: Vec<MempoolTransaction>,
    next_page_cursor_bytes: Option<Vec<u8>>,
) -> Result<MempoolSnapshotPage, ChainSourceError> {
    MempoolSnapshotPage::new(
        request,
        chain_epoch,
        40,
        events_resume_cursor,
        transactions,
        next_page_cursor_bytes,
    )
}

#[test]
fn a_walk_keeps_its_page_size_and_event_anchor_on_every_page() -> Result<(), TestError> {
    let epoch = testnet_epoch()?;
    let first_request = MempoolSnapshotRequest::first_page(PAGE_SIZE);
    assert_eq!(first_request.page_cursor_bytes(), None);
    assert_eq!(first_request.network(), None);
    let first_page = page(
        epoch,
        &first_request,
        Some(anchor()),
        vec![
            transaction(Network::Testnet, 1),
            transaction(Network::Testnet, 2),
        ],
        Some(b"page-2".to_vec()),
    )?;

    let second_request = first_page.next_page_request().ok_or(TestError::Unexpected(
        "a continued page names its successor",
    ))?;
    assert_eq!(second_request.max_entry_count(), PAGE_SIZE);
    assert_eq!(second_request.page_cursor_bytes(), Some(&b"page-2"[..]));

    assert_eq!(second_request.network(), Some(Network::Testnet));
    let last_page = page(
        epoch,
        &second_request,
        Some(anchor()),
        vec![transaction(Network::Testnet, 3)],
        None,
    )?;
    assert!(last_page.next_page_request().is_none());
    assert_eq!(last_page.transactions().len(), 1);
    assert_eq!(last_page.snapshot_age_ms(), 40);
    assert_eq!(last_page.chain_epoch(), epoch);
    assert_eq!(
        last_page.event_stream_start(),
        MempoolEventStreamStart::AfterCursor(anchor())
    );
    assert_eq!(
        first_page.event_stream_start(),
        last_page.event_stream_start()
    );
    Ok(())
}

#[test]
fn a_walk_from_a_source_without_events_subscribes_from_the_earliest_retained()
-> Result<(), TestError> {
    let epoch = testnet_epoch()?;
    let empty_mempool = page(
        epoch,
        &MempoolSnapshotRequest::first_page(PAGE_SIZE),
        None,
        Vec::new(),
        None,
    )?;
    assert_eq!(empty_mempool.transactions(), &[]);
    assert_eq!(
        empty_mempool.event_stream_start(),
        MempoolEventStreamStart::EarliestRetained
    );
    Ok(())
}

#[test]
fn a_page_above_the_requested_size_is_malformed() -> Result<(), TestError> {
    let epoch = testnet_epoch()?;
    let oversized = page(
        epoch,
        &MempoolSnapshotRequest::first_page(NonZeroU32::MIN),
        None,
        vec![
            transaction(Network::Testnet, 1),
            transaction(Network::Testnet, 2),
        ],
        None,
    );
    let Err(error) = oversized else {
        unreachable!("a page above the requested size is rejected")
    };
    assert!(matches!(
        error,
        ChainSourceError::MalformedMempoolSnapshot { .. }
    ));
    assert_eq!(error.posture(), FailurePosture::RequiresOperator);
    Ok(())
}

#[test]
fn a_continued_page_with_another_event_anchor_is_malformed() -> Result<(), TestError> {
    let epoch = testnet_epoch()?;
    let first_page = page(
        epoch,
        &MempoolSnapshotRequest::first_page(NonZeroU32::MIN),
        Some(anchor()),
        vec![transaction(Network::Testnet, 1)],
        Some(b"page-2".to_vec()),
    )?;
    let second_request = first_page.next_page_request().ok_or(TestError::Unexpected(
        "a continued page names its successor",
    ))?;
    for moved_anchor in [
        Some(MempoolEventCursor::from_bytes(Network::Testnet, *b"later")),
        None,
    ] {
        assert!(matches!(
            page(
                epoch,
                &second_request,
                moved_anchor,
                vec![transaction(Network::Testnet, 2)],
                None
            ),
            Err(ChainSourceError::MalformedMempoolSnapshot { .. })
        ));
    }
    Ok(())
}

#[test]
fn continued_pages_must_advance_on_the_original_network() -> Result<(), TestError> {
    let epoch = testnet_epoch()?;
    let request = page(
        epoch,
        &MempoolSnapshotRequest::first_page(PAGE_SIZE),
        Some(anchor()),
        vec![transaction(Network::Testnet, 1)],
        Some(b"page-2".to_vec()),
    )?
    .next_page_request()
    .ok_or(TestError::Unexpected("missing continuation"))?;
    for cursor in [Vec::new(), b"page-2".to_vec()] {
        assert!(matches!(
            page(
                epoch,
                &request,
                Some(anchor()),
                vec![transaction(Network::Testnet, 2)],
                Some(cursor)
            ),
            Err(ChainSourceError::MalformedMempoolSnapshot { .. })
        ));
    }
    let foreign = ChainEpoch::new(
        ChainEpochId::new(4),
        Network::Mainnet,
        epoch.visible_tip(),
        epoch.settled_tip(),
    )
    .ok_or(TestError::InconsistentEpoch)?;
    assert!(matches!(
        page(foreign, &request, Some(anchor()), Vec::new(), None),
        Err(ChainSourceError::NetworkMismatch { .. })
    ));
    Ok(())
}

#[test]
fn a_continuing_page_without_transactions_is_malformed() -> Result<(), TestError> {
    let epoch = testnet_epoch()?;
    assert!(matches!(
        page(
            epoch,
            &MempoolSnapshotRequest::first_page(PAGE_SIZE),
            None,
            Vec::new(),
            Some(b"page-2".to_vec()),
        ),
        Err(ChainSourceError::MalformedMempoolSnapshot { .. })
    ));
    Ok(())
}

#[test]
fn a_transaction_from_another_network_is_rejected() -> Result<(), TestError> {
    let epoch = testnet_epoch()?;
    assert!(matches!(
        page(
            epoch,
            &MempoolSnapshotRequest::first_page(PAGE_SIZE),
            None,
            vec![
                transaction(Network::Testnet, 1),
                transaction(Network::Mainnet, 2),
            ],
            None,
        ),
        Err(ChainSourceError::NetworkMismatch {
            chain_source_network: Network::Testnet,
            requested_network: Network::Mainnet,
        })
    ));
    Ok(())
}

#[test]
fn a_snapshot_refuses_a_foreign_event_cursor() -> Result<(), TestError> {
    let foreign = MempoolEventCursor::from_bytes(Network::Mainnet, OPAQUE_BYTES);
    assert!(matches!(
        page(
            testnet_epoch()?,
            &MempoolSnapshotRequest::first_page(PAGE_SIZE),
            Some(foreign),
            Vec::new(),
            None,
        ),
        Err(ChainSourceError::NetworkMismatch {
            chain_source_network: Network::Testnet,
            requested_network: Network::Mainnet,
        })
    ));
    Ok(())
}

#[test]
fn debug_output_omits_cursors_and_transaction_bytes() -> Result<(), TestError> {
    let epoch = testnet_epoch()?;
    let first_page = page(
        epoch,
        &MempoolSnapshotRequest::first_page(NonZeroU32::MIN),
        Some(anchor()),
        vec![transaction(Network::Testnet, 1)],
        Some(OPAQUE_BYTES.to_vec()),
    )?;
    let continuation = first_page.next_page_request().ok_or(TestError::Unexpected(
        "a continued page names its successor",
    ))?;
    let rendered = [
        format!("{first_page:?}"),
        format!("{continuation:?}"),
        format!("{:?}", anchor()),
        format!("{:?}", first_page.event_stream_start()),
        format!("{:?}", transaction(Network::Testnet, 1)),
    ];
    let opaque_renderings = [
        format!("{:?}", OPAQUE_BYTES.to_vec()),
        "deadbeef".to_owned(),
    ];
    for debug in &rendered {
        for opaque in &opaque_renderings {
            assert!(!debug.contains(opaque.trim_matches(['[', ']'])), "{debug}");
        }
    }
    Ok(())
}

#[test]
fn mempool_cursor_failures_direct_a_fresh_snapshot() {
    assert_eq!(
        ChainSourceError::MempoolCursorExpired.posture(),
        FailurePosture::Restartable
    );
    assert_eq!(
        ChainSourceError::MempoolCursorInvalid.posture(),
        FailurePosture::NotRetryable
    );
}

#[cfg(feature = "zinder")]
#[test]
fn zinder_chain_source_offers_mempool_reads_beside_its_chain_reads() {
    fn as_chain_source(source: &dyn zally_chain::MempoolSource) -> &dyn zally_chain::ChainSource {
        source
    }
    fn assert_mempool_source<Source: zally_chain::MempoolSource>() {}

    assert_mempool_source::<zally_chain::ZinderChainSource>();
    let _: fn(&dyn zally_chain::MempoolSource) -> &dyn zally_chain::ChainSource = as_chain_source;
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("fixture epoch is inconsistent")]
    InconsistentEpoch,
    #[error("chain source error: {0}")]
    ChainSource(#[from] ChainSourceError),
    #[error("unexpected outcome: {0}")]
    Unexpected(&'static str),
}
