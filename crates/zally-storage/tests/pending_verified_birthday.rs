//! A wallet created or reset at a verified birthday keeps the birthday pending, across
//! restarts, until a scan starting at the birthday passes its check against a verified tree
//! state. While it is pending, storage refuses unchecked scans and unchecked resets, and a
//! failed check leaves the birthday and the wallet's chain state as they were.
//!
//! Fixtures (`tests/fixtures/`): captured Zcash Testnet compact blocks 4009900-4009999 and
//! `z_gettreestate` responses at heights 4009899, 4009949, and 4009999.

#[path = "fixtures/scan_artifact.rs"]
mod scan_artifact;

use std::ops::Range;

use tempfile::TempDir;
use zally_core::{BlockHash, BlockHeight, FailurePosture, Network, TreeStateArtifact};
use zally_keys::{SeedMaterial, SeedMaterialError};
use zally_storage::{
    ChainTips, CheckedBirthdayStorage, CommitmentTreeRoots, ScanRequest, Sqlite, SqliteOptions,
    StorageError, WalletStorage,
};

const ANCHOR_HEIGHT: u32 = 4_009_899;
const BIRTHDAY: u32 = ANCHOR_HEIGHT + 1;
const RANGE_SPLIT: u32 = 4_009_949;
const RANGE_END: u32 = 4_009_999;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_birthday_survives_reopen_and_refuses_unchecked_scans() -> Result<(), TestError> {
    let (storage, temp) = verified_wallet().await?;
    drop(storage);
    let storage = open(&temp).await?;
    assert_eq!(pending(&storage).await?, Some(BlockHeight::from(BIRTHDAY)));
    let before = WalletChainView::read(&storage).await?;

    let scanned = storage
        .scan_blocks(request_after(ANCHOR_HEIGHT, RANGE_SPLIT)?)
        .await;
    assert_eq!(refused_birthday(scanned)?, BlockHeight::from(BIRTHDAY));
    let chain_tips = ChainTips {
        visible: BlockHeight::from(RANGE_SPLIT),
        settled: BlockHeight::from(ANCHOR_HEIGHT),
    };
    let scanned = storage
        .scan_blocks_to_tip(chain_tips, request_after(ANCHOR_HEIGHT, RANGE_SPLIT)?)
        .await;
    assert_eq!(refused_birthday(scanned)?, BlockHeight::from(BIRTHDAY));

    assert_eq!(WalletChainView::read(&storage).await?, before);
    assert_eq!(pending(&storage).await?, Some(BlockHeight::from(BIRTHDAY)));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_cannot_replace_the_pending_predecessor_or_advance_the_cursor()
-> Result<(), TestError> {
    let (storage, temp) = verified_wallet().await?;
    storage.record_chain_event_cursor(vec![1]).await?;
    let before = WalletChainView::read(&storage).await?;
    let mut unverified = chain_state_at(ANCHOR_HEIGHT)?;
    unverified.block_hash = BlockHash::from_bytes([7; 32]);
    let rewind = storage.revert_blocks_above(unverified, Some(vec![2])).await;
    assert_eq!(refused_birthday(rewind)?, BlockHeight::from(BIRTHDAY));
    drop(storage);
    let reopened = open(&temp).await?;
    assert_eq!(pending(&reopened).await?, Some(BlockHeight::from(BIRTHDAY)));
    assert_eq!(reopened.find_chain_event_cursor().await?, Some(vec![1]));
    assert_eq!(WalletChainView::read(&reopened).await?, before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completing_a_birthday_twice_leaves_later_scans_alone() -> Result<(), TestError> {
    let (storage, temp) = verified_wallet().await?;
    let finished = storage
        .scan_pending_birthday(
            request_after(ANCHOR_HEIGHT, RANGE_SPLIT)?,
            chain_state_at(RANGE_SPLIT)?,
        )
        .await?;
    assert_eq!(
        finished.map(|scan| scan.scanned_to_height),
        Some(BlockHeight::from(RANGE_SPLIT))
    );
    storage
        .scan_blocks(request_after(RANGE_SPLIT, RANGE_END)?)
        .await?;
    let before = WalletChainView::read(&storage).await?;
    drop(storage);
    let reopened = open(&temp).await?;
    let repeated = reopened
        .scan_pending_birthday(
            request_after(ANCHOR_HEIGHT, RANGE_SPLIT)?,
            chain_state_at(RANGE_SPLIT)?,
        )
        .await?;
    assert!(repeated.is_none());
    assert_eq!(WalletChainView::read(&reopened).await?, before);
    Ok(())
}

/// The checked first scan completes the birthday durably, and ordinary scans resume from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checked_birthday_scan_completes_birthday_and_resumes_ordinary_scans()
-> Result<(), TestError> {
    let (storage, temp) = verified_wallet().await?;

    let scanned = storage
        .scan_blocks_to_state(
            request_after(ANCHOR_HEIGHT, RANGE_SPLIT)?,
            chain_state_at(RANGE_SPLIT)?,
        )
        .await?;
    assert_eq!(scanned.scanned_to_height, BlockHeight::from(RANGE_SPLIT));
    assert_eq!(pending(&storage).await?, None);

    drop(storage);
    let storage = open(&temp).await?;
    assert_eq!(pending(&storage).await?, None);
    let scanned = storage
        .scan_blocks(request_after(RANGE_SPLIT, RANGE_END)?)
        .await?;
    assert_eq!(scanned.scanned_to_height, BlockHeight::from(RANGE_END));
    assert_roots_match(&storage, chain_state_at(RANGE_END)?).await
}

/// A birthday scan that fails its check after scanning commits nothing and keeps the
/// birthday pending, across a restart, for a scan that passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_birthday_scan_keeps_birthday_pending_and_wallet_unchanged() -> Result<(), TestError>
{
    let (storage, temp) = verified_wallet().await?;
    let before = WalletChainView::read(&storage).await?;
    let expected = chain_state_at(RANGE_END)?;
    let mut stale = expected.clone();
    stale
        .orchard_final_state_bytes
        .clone_from(&chain_state_at(RANGE_SPLIT)?.orchard_final_state_bytes);

    let scanned = storage
        .scan_blocks_to_state(request_after(ANCHOR_HEIGHT, RANGE_END)?, stale)
        .await;

    assert_eq!(
        mismatched_field(scanned)?,
        "expected.orchard_final_state_bytes"
    );
    assert_eq!(WalletChainView::read(&storage).await?, before);
    drop(storage);
    let storage = open(&temp).await?;
    assert_eq!(pending(&storage).await?, Some(BlockHeight::from(BIRTHDAY)));
    assert_eq!(WalletChainView::read(&storage).await?, before);

    storage
        .scan_blocks_to_state(request_after(ANCHOR_HEIGHT, RANGE_END)?, expected.clone())
        .await?;
    assert_eq!(pending(&storage).await?, None);
    assert_roots_match(&storage, expected).await
}

/// Only a checked scan that starts at the birthday, from the verified prior block, may
/// complete it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn birthday_scan_must_start_at_birthday_from_verified_prior_block() -> Result<(), TestError> {
    let (storage, _temp) = verified_wallet().await?;
    let before = WalletChainView::read(&storage).await?;

    let scanned = storage
        .scan_blocks_to_state(
            request_after(RANGE_SPLIT, RANGE_END)?,
            chain_state_at(RANGE_END)?,
        )
        .await;
    assert_eq!(refused_birthday(scanned)?, BlockHeight::from(BIRTHDAY));

    let other_prior = BlockHash::from_bytes([0xcd; 32]);
    let mut forked = request_after(ANCHOR_HEIGHT, RANGE_END)?;
    forked.from_state.block_hash = other_prior;
    forked.blocks[0].previous_block_hash = other_prior;
    let scanned = storage
        .scan_blocks_to_state(forked, chain_state_at(RANGE_END)?)
        .await;
    match scanned {
        Err(error @ StorageError::ScanStateMismatch { height, field, .. }) => {
            assert_eq!(field, "prior.block_hash");
            assert_eq!(height, BlockHeight::from(ANCHOR_HEIGHT));
            assert_eq!(error.posture(), FailurePosture::RequiresOperator);
        }
        Err(error) => return Err(TestError::Storage(error)),
        Ok(done) => return Err(TestError::Committed(format!("{done:?}"))),
    }

    assert_eq!(WalletChainView::read(&storage).await?, before);
    assert_eq!(pending(&storage).await?, Some(BlockHeight::from(BIRTHDAY)));
    Ok(())
}

/// An unchecked reset would erase the pending birthday, so it is refused whether or not the
/// handle had opened the database, and the wallet stays usable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchecked_reset_is_refused_while_birthday_pending() -> Result<(), TestError> {
    let (storage, temp) = verified_wallet().await?;
    let seed = seed()?;
    let account_id = storage.find_account_for_seed(&seed).await?;

    let reset = storage
        .recreate_with_account(&seed, chain_state_at(ANCHOR_HEIGHT)?)
        .await;
    assert_eq!(refused_birthday(reset)?, BlockHeight::from(BIRTHDAY));
    assert_eq!(storage.find_account_for_seed(&seed).await?, account_id);
    assert_eq!(pending(&storage).await?, Some(BlockHeight::from(BIRTHDAY)));

    drop(storage);
    let unopened = Sqlite::new(wallet_options(&temp));
    let reset = unopened
        .recreate_with_account(&seed, chain_state_at(ANCHOR_HEIGHT)?)
        .await;
    assert_eq!(refused_birthday(reset)?, BlockHeight::from(BIRTHDAY));
    unopened.open_or_create().await?;
    assert_eq!(unopened.find_account_for_seed(&seed).await?, account_id);
    assert_eq!(pending(&unopened).await?, Some(BlockHeight::from(BIRTHDAY)));
    Ok(())
}

/// Creating a second account fails before it records anything, so the first account's
/// pending birthday stays as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_account_leaves_pending_birthday_alone() -> Result<(), TestError> {
    let (storage, _temp) = verified_wallet().await?;
    let seed = seed()?;

    let created = checked(&storage)?
        .create_account_for_verified_birthday(&seed, chain_state_at(RANGE_SPLIT)?)
        .await;
    assert!(matches!(created, Err(StorageError::AccountAlreadyExists)));
    let created = storage
        .create_account_for_seed(&seed, chain_state_at(RANGE_SPLIT)?)
        .await;
    assert!(matches!(created, Err(StorageError::AccountAlreadyExists)));

    assert_eq!(pending(&storage).await?, Some(BlockHeight::from(BIRTHDAY)));
    Ok(())
}

/// A verified reset records its own pending birthday, never the discarded database's, and
/// keeps the payment ledger.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verified_reset_replaces_pending_birthday_and_keeps_ledger() -> Result<(), TestError> {
    let (storage, temp) = verified_wallet().await?;
    let seed = seed()?;
    let account_id = storage.find_account_for_seed(&seed).await?;
    storage.record_chain_event_cursor(vec![1, 2, 3]).await?;

    let reset_account_id = checked(&storage)?
        .recreate_with_verified_birthday(&seed, chain_state_at(RANGE_SPLIT)?)
        .await?;

    assert_eq!(Some(reset_account_id), account_id);
    assert_eq!(
        pending(&storage).await?,
        Some(BlockHeight::from(RANGE_SPLIT + 1))
    );
    assert_eq!(
        storage.find_chain_event_cursor().await?,
        Some(vec![1, 2, 3])
    );
    drop(storage);
    let storage = open(&temp).await?;
    assert_eq!(
        pending(&storage).await?,
        Some(BlockHeight::from(RANGE_SPLIT + 1))
    );

    storage
        .update_chain_tip(BlockHeight::from(RANGE_END))
        .await?;
    storage
        .scan_blocks_to_state(
            request_after(RANGE_SPLIT, RANGE_END)?,
            chain_state_at(RANGE_END)?,
        )
        .await?;
    assert_eq!(pending(&storage).await?, None);
    assert_roots_match(&storage, chain_state_at(RANGE_END)?).await
}

/// A verified reset discards an ordinary wallet's unchecked scans and holds the rebuilt
/// wallet to a checked first scan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verified_reset_holds_an_ordinary_wallet_to_a_checked_scan() -> Result<(), TestError> {
    let temp = TempDir::new()?;
    let storage = open(&temp).await?;
    let seed = seed()?;
    storage
        .create_account_for_seed(&seed, chain_state_at(ANCHOR_HEIGHT)?)
        .await?;
    storage
        .update_chain_tip(BlockHeight::from(RANGE_END))
        .await?;
    assert_eq!(pending(&storage).await?, None);
    storage
        .scan_blocks(request_after(ANCHOR_HEIGHT, RANGE_SPLIT)?)
        .await?;

    checked(&storage)?
        .recreate_with_verified_birthday(&seed, chain_state_at(ANCHOR_HEIGHT)?)
        .await?;

    assert_eq!(pending(&storage).await?, Some(BlockHeight::from(BIRTHDAY)));
    assert_eq!(storage.find_highest_scanned_height().await?, None);
    let scanned = storage
        .scan_blocks(request_after(ANCHOR_HEIGHT, RANGE_SPLIT)?)
        .await;
    assert_eq!(refused_birthday(scanned)?, BlockHeight::from(BIRTHDAY));
    Ok(())
}

/// The wallet chain state a refused or failed scan must leave as it was.
#[derive(Debug, PartialEq)]
struct WalletChainView {
    highest_scanned_height: Option<BlockHeight>,
    fully_scanned_height: Option<BlockHeight>,
    chain_tips: Option<ChainTips>,
    roots: CommitmentTreeRoots,
    unscanned_ranges: Vec<(Range<u32>, String)>,
}

impl WalletChainView {
    async fn read(storage: &Sqlite) -> Result<Self, TestError> {
        Ok(Self {
            highest_scanned_height: storage.find_highest_scanned_height().await?,
            fully_scanned_height: storage.fully_scanned_height().await?,
            chain_tips: storage.find_chain_tips().await?,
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

async fn assert_roots_match(
    storage: &Sqlite,
    expected: TreeStateArtifact,
) -> Result<(), TestError> {
    let height = expected.height;
    let chain = storage.tree_state_roots(expected).await?;
    let wallet = storage.commitment_tree_roots().await?;
    assert_eq!(storage.find_highest_scanned_height().await?, Some(height));
    assert_eq!(wallet.sapling, chain.sapling);
    assert_eq!(wallet.orchard, chain.orchard);
    Ok(())
}

/// A wallet created at the verified birthday after [`ANCHOR_HEIGHT`], whose chain tip is
/// [`RANGE_END`], so the scan queue holds the fixture range.
async fn verified_wallet() -> Result<(Sqlite, TempDir), TestError> {
    let temp = TempDir::new()?;
    let storage = open(&temp).await?;
    checked(&storage)?
        .create_account_for_verified_birthday(&seed()?, chain_state_at(ANCHOR_HEIGHT)?)
        .await?;
    storage
        .update_chain_tip(BlockHeight::from(RANGE_END))
        .await?;
    Ok((storage, temp))
}

fn wallet_options(temp: &TempDir) -> SqliteOptions {
    SqliteOptions::for_network(Network::Testnet, temp.path().join("wallet.db"))
}

async fn open(temp: &TempDir) -> Result<Sqlite, TestError> {
    let storage = Sqlite::new(wallet_options(temp));
    storage.open_or_create().await?;
    Ok(storage)
}

fn checked(storage: &Sqlite) -> Result<&dyn CheckedBirthdayStorage, TestError> {
    storage
        .checked_birthdays()
        .ok_or(TestError::CheckedBirthdaysUnsupported)
}

async fn pending(storage: &Sqlite) -> Result<Option<BlockHeight>, TestError> {
    Ok(checked(storage)?.pending_verified_birthday().await?)
}

fn seed() -> Result<SeedMaterial, TestError> {
    Ok(SeedMaterial::from_raw_bytes(vec![7u8; 32])?)
}

/// Blocks after the fixture state at `prior_height` through `to_height`.
fn request_after(prior_height: u32, to_height: u32) -> Result<ScanRequest, TestError> {
    Ok(ScanRequest::new(
        scan_artifact::testnet_compact_blocks(u64::from(prior_height) + 1, u64::from(to_height))?,
        BlockHeight::from(prior_height + 1),
        chain_state_at(prior_height)?,
    ))
}

fn chain_state_at(height: u32) -> Result<TreeStateArtifact, TestError> {
    Ok(scan_artifact::testnet_chain_state_at(height)?)
}

fn refused_birthday<T: std::fmt::Debug>(
    outcome: Result<T, StorageError>,
) -> Result<BlockHeight, TestError> {
    match outcome {
        Err(error @ StorageError::VerifiedBirthdayPending { birthday }) => {
            assert_eq!(error.posture(), FailurePosture::RequiresOperator);
            Ok(birthday)
        }
        Err(error) => Err(TestError::Storage(error)),
        Ok(done) => Err(TestError::Committed(format!("{done:?}"))),
    }
}

fn mismatched_field<T: std::fmt::Debug>(
    outcome: Result<T, StorageError>,
) -> Result<&'static str, TestError> {
    match outcome {
        Err(error @ StorageError::ScanStateMismatch { field, .. }) => {
            assert_eq!(error.posture(), FailurePosture::RequiresOperator);
            Ok(field)
        }
        Err(error) => Err(TestError::Storage(error)),
        Ok(done) => Err(TestError::Committed(format!("{done:?}"))),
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
    #[error("Sqlite must offer checked birthdays")]
    CheckedBirthdaysUnsupported,
    #[error("an operation that must be refused succeeded: {0}")]
    Committed(String),
}
