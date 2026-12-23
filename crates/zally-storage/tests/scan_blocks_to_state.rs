//! `WalletStorage::scan_blocks_to_state` keeps a scan only when it ends at the expected tree
//! state. The last block's identity and every pool's tree size and root must match.
//! A failed check leaves no scanned block, note commitment tree change, or scan-queue
//! progress behind, and the same wallet can then scan the range again.
//!
//! Fixtures (`tests/fixtures/`): captured Zcash Testnet compact blocks 4009900-4009999 (66
//! Orchard note commitments, no Sapling outputs, Ironwood inactive) and `z_gettreestate`
//! responses at heights 4009899, 4009949, and 4009999.

#[path = "fixtures/scan_artifact.rs"]
mod scan_artifact;

use std::ops::Range;

use incrementalmerkletree::Hashable as _;
use tempfile::TempDir;
use zally_core::{BlockHash, BlockHeight, FailurePosture, Network, TreeStateArtifact};
use zally_keys::{SeedMaterial, SeedMaterialError};
use zally_storage::{
    CommitmentTreeRoots, ScanRequest, ScanResult, Sqlite, SqliteOptions, StorageError,
    WalletStorage,
};
use zcash_primitives::merkle_tree::{read_commitment_tree, write_commitment_tree};

const ANCHOR_HEIGHT: u32 = 4_009_899;
const RANGE_SPLIT: u32 = 4_009_949;
const RANGE_END: u32 = 4_009_999;

/// `z_gettreestate` encoding of an empty note commitment tree: no left leaf, no right leaf,
/// and no parents.
const EMPTY_TREE_BYTES: [u8; 3] = [0, 0, 0];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scan_reaching_expected_state_commits() -> Result<(), TestError> {
    let (storage, _temp) = fresh_wallet().await?;
    let expected = chain_state_at(RANGE_END)?;

    let scanned = storage
        .scan_blocks_to_state(full_range_request()?, expected.clone())
        .await?;

    assert_eq!(scanned.scanned_to_height, BlockHeight::from(RANGE_END));
    assert_eq!(scanned.block_count, u64::from(RANGE_END - ANCHOR_HEIGHT));
    assert_scanned_to_expected(&storage, &expected).await
}

/// The scan queue visits the chain tip before older blocks, so a checked scan can end where a
/// range scanned earlier begins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checked_scan_can_meet_a_range_scanned_earlier() -> Result<(), TestError> {
    let (storage, _temp) = fresh_wallet().await?;
    storage
        .scan_blocks_to_state(
            range_request(RANGE_SPLIT, RANGE_END)?,
            chain_state_at(RANGE_END)?,
        )
        .await?;
    let split = chain_state_at(RANGE_SPLIT)?;
    let mut wrong_split = split.clone();
    wrong_split
        .orchard_final_state_bytes
        .clone_from(&chain_state_at(ANCHOR_HEIGHT)?.orchard_final_state_bytes);

    let refused = storage
        .scan_blocks_to_state(range_request(ANCHOR_HEIGHT, RANGE_SPLIT)?, wrong_split)
        .await;
    assert_eq!(
        invalid_field(refused)?,
        "expected.orchard_final_state_bytes"
    );

    storage
        .scan_blocks_to_state(range_request(ANCHOR_HEIGHT, RANGE_SPLIT)?, split.clone())
        .await?;
    let split_roots = storage
        .commitment_tree_roots_at(BlockHeight::from(RANGE_SPLIT))
        .await?;
    let chain_roots = storage.tree_state_roots(split).await?;
    assert_eq!(split_roots.sapling, chain_roots.sapling);
    assert_eq!(split_roots.orchard, chain_roots.orchard);
    assert_scanned_to_expected(&storage, &chain_state_at(RANGE_END)?).await
}

/// An inactive pool's empty frontier may arrive as no bytes or as an encoded empty tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encoded_empty_frontier_matches_unused_pool() -> Result<(), TestError> {
    let (storage, _temp) = fresh_wallet().await?;
    let mut expected = chain_state_at(RANGE_END)?;
    expected.ironwood_final_state_bytes = EMPTY_TREE_BYTES.to_vec();

    storage
        .scan_blocks_to_state(full_range_request()?, expected.clone())
        .await?;

    assert_scanned_to_expected(&storage, &expected).await
}

/// The expected state names Ironwood note commitments the scanned blocks never added.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pool_missing_from_wallet_rolls_back() -> Result<(), TestError> {
    let (storage, _temp) = fresh_wallet().await?;
    let before = WalletChainView::read(&storage).await?;
    let mut expected = chain_state_at(RANGE_END)?;
    expected
        .ironwood_final_state_bytes
        .clone_from(&expected.orchard_final_state_bytes);

    let outcome = storage
        .scan_blocks_to_state(full_range_request()?, expected)
        .await;

    assert_eq!(
        invalid_field(outcome)?,
        "expected.ironwood_final_state_bytes"
    );
    assert_eq!(WalletChainView::read(&storage).await?, before);
    Ok(())
}

/// The expected state claims an empty Sapling tree the wallet's anchored frontier fills.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pool_missing_from_expected_state_rolls_back() -> Result<(), TestError> {
    let (storage, _temp) = fresh_wallet().await?;
    let before = WalletChainView::read(&storage).await?;
    let mut expected = chain_state_at(RANGE_END)?;
    expected.sapling_final_state_bytes = EMPTY_TREE_BYTES.to_vec();

    let outcome = storage
        .scan_blocks_to_state(full_range_request()?, expected)
        .await;

    assert_eq!(
        invalid_field(outcome)?,
        "expected.sapling_final_state_bytes"
    );
    assert_eq!(WalletChainView::read(&storage).await?, before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn equal_roots_at_different_tree_sizes_do_not_complete_the_scan() -> Result<(), TestError> {
    let (storage, _temp) = fresh_wallet().await?;
    let before = WalletChainView::read(&storage).await?;
    let mut expected = chain_state_at(RANGE_END)?;
    let mut tree: sapling::CommitmentTree =
        read_commitment_tree(expected.sapling_final_state_bytes.as_slice())?;
    let root = tree.root();
    assert!(tree.append(sapling::Node::empty_leaf()).is_ok());
    assert_eq!(tree.root(), root);
    expected.sapling_final_state_bytes.clear();
    write_commitment_tree(&tree, &mut expected.sapling_final_state_bytes)?;

    let outcome = storage
        .scan_blocks_to_state(full_range_request()?, expected)
        .await;
    assert_eq!(
        invalid_field(outcome)?,
        "expected.sapling_final_state_bytes"
    );
    assert_eq!(WalletChainView::read(&storage).await?, before);
    Ok(())
}

/// A root mismatch found after scanning discards every write of the scan, and a scan of the
/// same range against the right state then commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_mismatch_rolls_back_and_rescan_commits() -> Result<(), TestError> {
    let (storage, _temp) = fresh_wallet().await?;
    let before = WalletChainView::read(&storage).await?;
    let expected = chain_state_at(RANGE_END)?;
    let mut different = expected.clone();
    let tree: sapling::CommitmentTree =
        read_commitment_tree(expected.sapling_final_state_bytes.as_slice())?;
    let altered = sapling::CommitmentTree::from_parts(
        Some(sapling::Node::empty_leaf()),
        *tree.right(),
        tree.parents().clone(),
    )
    .map_err(|()| std::io::Error::other("invalid Sapling frontier"))?;
    assert_eq!(altered.size(), tree.size());
    assert_ne!(altered.root().to_bytes(), tree.root().to_bytes());
    different.sapling_final_state_bytes.clear();
    write_commitment_tree(&altered, &mut different.sapling_final_state_bytes)?;

    let outcome = storage
        .scan_blocks_to_state(full_range_request()?, different)
        .await;

    assert_eq!(
        invalid_field(outcome)?,
        "expected.sapling_final_state_bytes"
    );
    assert_eq!(WalletChainView::read(&storage).await?, before);

    storage
        .scan_blocks_to_state(full_range_request()?, expected.clone())
        .await?;
    assert_scanned_to_expected(&storage, &expected).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checked_scan_refuses_skipped_or_disconnected_interior_blocks() -> Result<(), TestError> {
    let (storage, _temp) = fresh_wallet().await?;
    let before = WalletChainView::read(&storage).await?;
    let expected = chain_state_at(RANGE_END)?;
    let mut skipped = full_range_request()?;
    let mut stale = skipped.blocks[0].clone();
    stale.height = BlockHeight::from(ANCHOR_HEIGHT);
    skipped.blocks.insert(1, stale);
    let mut duplicate = full_range_request()?;
    duplicate.blocks.insert(1, duplicate.blocks[0].clone());
    let mut reordered = full_range_request()?;
    reordered.blocks.swap(1, 2);
    let mut unlinked = full_range_request()?;
    unlinked.blocks[1].previous_block_hash = BlockHash::from_bytes([0xcd; 32]);
    for (request, field) in [
        (skipped, "scan_request.blocks.height"),
        (duplicate, "scan_request.blocks.height"),
        (reordered, "scan_request.blocks.height"),
        (unlinked, "scan_request.blocks.previous_block_hash"),
    ] {
        let outcome = storage
            .scan_blocks_to_state(request, expected.clone())
            .await;
        assert_eq!(invalid_field(outcome)?, field);
        assert_eq!(WalletChainView::read(&storage).await?, before);
    }
    Ok(())
}

/// Blocks that do not run from the starting state to the expected block are refused before
/// anything is scanned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocks_not_spanning_states_are_refused() -> Result<(), TestError> {
    let (storage, _temp) = fresh_wallet().await?;
    let before = WalletChainView::read(&storage).await?;
    let expected = chain_state_at(RANGE_END)?;

    let mut other_hash = expected.clone();
    other_hash.block_hash = BlockHash::from_bytes([0xab; 32]);
    let mut other_time = expected.clone();
    other_time.block_time_seconds = other_time.block_time_seconds.wrapping_add(1);
    let mut unlinked = full_range_request()?;
    unlinked.from_state.block_hash = BlockHash::from_bytes([0xcd; 32]);
    let mut empty = full_range_request()?;
    empty.blocks.clear();

    let cases = [
        (full_range_request()?, other_hash, "expected.block_hash"),
        (
            full_range_request()?,
            other_time,
            "expected.block_time_seconds",
        ),
        (
            full_range_request()?,
            chain_state_at(RANGE_SPLIT)?,
            "expected.height",
        ),
        (
            unlinked,
            expected.clone(),
            "scan_request.blocks.previous_block_hash",
        ),
        (empty, expected, "scan_request.blocks"),
    ];
    for (request, expected, field) in cases {
        let outcome = storage.scan_blocks_to_state(request, expected).await;
        assert_eq!(invalid_field(outcome)?, field);
        assert_eq!(WalletChainView::read(&storage).await?, before);
    }
    Ok(())
}

/// The wallet state a refused scan must leave as it was.
#[derive(Debug, PartialEq)]
struct WalletChainView {
    highest_scanned_height: Option<BlockHeight>,
    fully_scanned_height: Option<BlockHeight>,
    range_end_hash: Option<BlockHash>,
    roots: CommitmentTreeRoots,
    unscanned_ranges: Vec<(Range<u32>, String)>,
}

impl WalletChainView {
    async fn read(storage: &Sqlite) -> Result<Self, TestError> {
        Ok(Self {
            highest_scanned_height: storage.find_highest_scanned_height().await?,
            fully_scanned_height: storage.fully_scanned_height().await?,
            range_end_hash: storage
                .find_scanned_block_hash(BlockHeight::from(RANGE_END))
                .await?,
            roots: storage.commitment_tree_roots().await?,
            unscanned_ranges: storage
                .suggest_scan_ranges()
                .await?
                .into_iter()
                .map(|range| {
                    let heights = range.block_range();
                    (
                        u32::from(heights.start)..u32::from(heights.end),
                        format!("{:?}", range.priority()),
                    )
                })
                .collect(),
        })
    }
}

async fn assert_scanned_to_expected(
    storage: &Sqlite,
    expected: &TreeStateArtifact,
) -> Result<(), TestError> {
    let view = WalletChainView::read(storage).await?;
    assert_eq!(view.highest_scanned_height, Some(expected.height));
    assert_eq!(view.range_end_hash, Some(expected.block_hash));
    assert!(
        view.unscanned_ranges
            .iter()
            .all(|(heights, _)| heights.end <= ANCHOR_HEIGHT + 1 || heights.start > RANGE_END),
        "the scanned range must leave the scan queue: {:?}",
        view.unscanned_ranges,
    );
    let chain = storage.tree_state_roots(expected.clone()).await?;
    assert_eq!(view.roots.sapling, chain.sapling);
    assert_eq!(view.roots.orchard, chain.orchard);
    assert_eq!(
        view.roots.ironwood, None,
        "the fixture range adds no Ironwood note commitments",
    );
    Ok(())
}

/// A wallet anchored at [`ANCHOR_HEIGHT`] whose chain tip is [`RANGE_END`], so the scan queue
/// holds the fixture range.
async fn fresh_wallet() -> Result<(Sqlite, TempDir), TestError> {
    let temp = TempDir::new()?;
    let storage = Sqlite::new(SqliteOptions::for_network(
        Network::Testnet,
        temp.path().join("wallet.db"),
    ));
    storage.open_or_create().await?;
    let seed = SeedMaterial::from_raw_bytes(vec![7u8; 32])?;
    storage
        .create_account_for_seed(&seed, chain_state_at(ANCHOR_HEIGHT)?)
        .await?;
    storage
        .update_chain_tip(BlockHeight::from(RANGE_END))
        .await?;
    Ok((storage, temp))
}

fn full_range_request() -> Result<ScanRequest, TestError> {
    range_request(ANCHOR_HEIGHT, RANGE_END)
}

/// The fixture blocks above `anchor_height`, up to `end_height`.
fn range_request(anchor_height: u32, end_height: u32) -> Result<ScanRequest, TestError> {
    Ok(ScanRequest::new(
        scan_artifact::testnet_compact_blocks(u64::from(anchor_height) + 1, u64::from(end_height))?,
        BlockHeight::from(anchor_height + 1),
        chain_state_at(anchor_height)?,
    ))
}

fn chain_state_at(height: u32) -> Result<TreeStateArtifact, TestError> {
    Ok(scan_artifact::testnet_chain_state_at(height)?)
}

fn invalid_field(outcome: Result<ScanResult, StorageError>) -> Result<&'static str, TestError> {
    match outcome {
        Err(error @ StorageError::ScanArtifactInvalid { field, .. }) => {
            assert!(field.starts_with("scan_request."));
            assert_eq!(error.posture(), FailurePosture::NotRetryable);
            Ok(field)
        }
        Err(error @ StorageError::ScanStateMismatch { field, .. }) => {
            assert!(field.starts_with("expected."));
            assert_eq!(error.posture(), FailurePosture::RequiresOperator);
            Ok(field)
        }
        Err(error) => Err(TestError::Storage(error)),
        Ok(scanned) => Err(TestError::Committed(scanned)),
    }
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("seed error: {0}")]
    Seed(#[from] SeedMaterialError),
    #[error("fixture error: {0}")]
    Fixture(#[from] scan_artifact::FixtureError),
    #[error("a scan that must be refused committed: {0:?}")]
    Committed(ScanResult),
}
