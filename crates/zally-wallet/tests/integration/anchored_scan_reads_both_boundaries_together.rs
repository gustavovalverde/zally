//! An anchored scan reads both boundary states in one call before writing.
//!
//! A source with a history anchor serves them through
//! [`ChainSource::scan_boundary_states`]. An ordinary scan keeps reading them one at a time.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use parking_lot::Mutex;
use zally_chain::{
    BlockHeightRange, BlockId, ChainEpoch, ChainEventEnvelopeStream, ChainEventStreamStart,
    ChainSource, ChainSourceError, CompactBlockStream, ShieldedPool, SubtreeIndex, SubtreeRoot,
    TransactionStatus, TransparentUtxo,
};
use zally_core::{BlockHeight, Network, TreeStateArtifact, TxId};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions};
use zally_storage::{Sqlite, SqliteOptions, WalletStorage};
use zally_testkit::{MockChainSource, TempWalletPath};
use zally_wallet::{RetryPolicy, Wallet, WalletError};

const BIRTHDAY_HEIGHT: u32 = 5;

#[tokio::test]
async fn anchored_first_scan_reads_both_boundaries_in_one_call() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let mock = Arc::new(MockChainSource::new(network));
    let tip = BlockHeight::from(30);
    mock.handle().advance_tip(tip);
    let anchored = RecordingChain::anchored_at(&mock, tip);
    let (wallet, _, _) = wallet_builder(&temp, network)
        .create(&anchored, birthday())
        .await?;
    assert_eq!(anchored.tree_state_reads(), [prior_to_birthday()]);

    let outcome = wallet
        .scan_pending_birthday(&anchored)
        .await?
        .ok_or(TestError::BirthdayNotScanned)?;

    assert_eq!(outcome.scanned_from_height, birthday());
    assert_eq!(
        heights(&anchored.boundary_reads()),
        [(prior_to_birthday(), outcome.scanned_to_height)]
    );
    assert_eq!(anchored.tree_state_reads(), [prior_to_birthday()]);
    Ok(())
}

#[tokio::test]
async fn simultaneous_birthday_scans_have_one_winner() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let mock = Arc::new(MockChainSource::new(network));
    let tip = BlockHeight::from(30);
    mock.handle().advance_tip(tip);
    let mut anchored = RecordingChain::anchored_at(&mock, tip);
    let (wallet, _, _) = wallet_builder(&temp, network)
        .create(&anchored, birthday())
        .await?;
    anchored.before_scan = Some(tokio::sync::Barrier::new(2));
    let (left, right) = tokio::join!(
        wallet.scan_pending_birthday(&anchored),
        wallet.scan_pending_birthday(&anchored),
    );
    let completed = [left?, right?].into_iter().flatten().collect::<Vec<_>>();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].scanned_from_height, birthday());
    assert_eq!(completed[0].scanned_to_height, birthday());
    assert_eq!(completed[0].block_count, 1);
    Ok(())
}

#[tokio::test]
async fn anchored_queued_scan_reads_both_boundaries_in_one_call() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let mock = Arc::new(MockChainSource::new(network));
    let handle = mock.handle();
    let recorded_tip = BlockHeight::from(20);
    handle.advance_tip(recorded_tip);
    let ordinary = RecordingChain::unanchored(&mock);
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let (wallet, _, _) = Wallet::builder(network, seed_sealing(&temp), storage.clone())
        .create(&ordinary, birthday())
        .await?;
    wallet.set_retry_policy(RetryPolicy::none());
    // Record the tip and queue its range without scanning it.
    handle.expire_epoch_on_next_compact_read();
    assert!(matches!(
        wallet.sync(&ordinary).await,
        Err(WalletError::ChainSource(
            ChainSourceError::ChainEpochPinUnavailable
        ))
    ));
    let anchor_height = BlockHeight::from(40);
    handle.advance_tip(anchor_height);
    let anchored = RecordingChain::anchored_at(&mock, anchor_height);

    let outcome = wallet.scan_queued_range(&anchored).await?;

    assert!(outcome.block_count > 1, "scanned {outcome:?}");
    assert!(outcome.scanned_to_height <= recorded_tip);
    let scan_start_prior = BlockHeight::from(outcome.scanned_from_height.as_u32() - 1);
    assert_eq!(
        heights(&anchored.boundary_reads()),
        [(scan_start_prior, outcome.scanned_to_height)]
    );
    assert_eq!(anchored.tree_state_reads(), []);
    assert_eq!(
        storage
            .find_scanned_block_hash(outcome.scanned_to_height)
            .await
            .map_err(WalletError::from)?,
        Some(handle.block_hash_at(outcome.scanned_to_height))
    );

    let ordinary_reads_before = ordinary.tree_state_reads().len();
    wallet.sync(&ordinary).await?;
    assert_eq!(ordinary.boundary_reads(), []);
    assert!(ordinary.tree_state_reads().len() > ordinary_reads_before);
    Ok(())
}

#[tokio::test]
async fn dense_anchored_scan_shrinks_under_one_pin_and_only_commits_the_verified_prefix()
-> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let mock = Arc::new(MockChainSource::new(network));
    let handle = mock.handle();
    let recorded_tip = BlockHeight::from(20);
    handle.advance_tip(recorded_tip);
    let ordinary = RecordingChain::unanchored(&mock);
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let (wallet, _, _) = Wallet::builder(network, seed_sealing(&temp), storage.clone())
        .create(&ordinary, birthday())
        .await?;
    wallet.set_retry_policy(RetryPolicy::none());
    // Record the tip and queue its range without scanning it.
    handle.expire_epoch_on_next_compact_read();
    assert!(matches!(
        wallet.sync(&ordinary).await,
        Err(WalletError::ChainSource(
            ChainSourceError::ChainEpochPinUnavailable
        ))
    ));
    let anchor_height = BlockHeight::from(40);
    handle.advance_tip(anchor_height);
    let mut anchored = RecordingChain::anchored_at(&mock, anchor_height);
    anchored.max_scan_blocks = Some(2);
    let first = wallet.scan_queued_range(&anchored).await?;
    assert!((1..=2).contains(&first.block_count));
    let calls = anchored.boundary_reads();
    assert!(calls.len() > 1);
    assert!(calls.windows(2).all(|pair| {
        pair[0].epoch_id == pair[1].epoch_id
            && pair[0].prior_height == pair[1].prior_height
            && pair[0].end_height > pair[1].end_height
    }));
    assert_eq!(
        calls.last().map(|call| call.end_height),
        Some(first.scanned_to_height)
    );
    let next = BlockHeight::from(first.scanned_to_height.as_u32() + 1);
    assert_eq!(
        storage
            .find_scanned_block_hash(next)
            .await
            .map_err(WalletError::from)?,
        None
    );
    let second = wallet.scan_queued_range(&anchored).await?;
    assert_eq!(second.scanned_from_height, next);
    assert_eq!(anchored.tree_state_reads(), []);
    Ok(())
}

#[tokio::test]
async fn lost_pin_reads_both_boundaries_again_under_a_fresh_epoch() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let mock = Arc::new(MockChainSource::new(network));
    let handle = mock.handle();
    let tip = BlockHeight::from(30);
    handle.advance_tip(tip);
    let anchored = RecordingChain::anchored_at(&mock, tip);
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let (wallet, _, _) = Wallet::builder(network, seed_sealing(&temp), storage.clone())
        .create(&anchored, birthday())
        .await?;

    // The end state is the second read inside the boundary call.
    handle.expire_epoch_on_tree_state_at(birthday());
    let outcome = wallet
        .scan_pending_birthday(&anchored)
        .await?
        .ok_or(TestError::BirthdayNotScanned)?;

    let reads = anchored.boundary_reads();
    assert_eq!(
        heights(&reads),
        [
            (prior_to_birthday(), outcome.scanned_to_height),
            (prior_to_birthday(), outcome.scanned_to_height),
        ]
    );
    assert_ne!(reads[0].epoch_id, reads[1].epoch_id);
    assert_eq!(handle.failures_consumed(), 1);
    assert_eq!(
        storage
            .find_scanned_block_hash(birthday())
            .await
            .map_err(WalletError::from)?,
        Some(handle.block_hash_at(birthday()))
    );
    Ok(())
}

#[tokio::test]
async fn swapped_boundaries_are_refused_before_any_block_is_written() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let mock = Arc::new(MockChainSource::new(network));
    let tip = BlockHeight::from(30);
    mock.handle().advance_tip(tip);
    let anchored = RecordingChain::anchored_at(&mock, tip);
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let (wallet, _, _) = Wallet::builder(network, seed_sealing(&temp), storage.clone())
        .create(&anchored, birthday())
        .await?;
    wallet.set_retry_policy(RetryPolicy::none());

    anchored
        .is_swapping_boundaries
        .store(true, Ordering::SeqCst);
    assert!(matches!(
        wallet.scan_pending_birthday(&anchored).await,
        Err(WalletError::ChainSource(
            ChainSourceError::TreeStateAnchorHeightMismatch {
                requested_height,
                returned_height,
            }
        )) if requested_height == prior_to_birthday() && returned_height == birthday()
    ));
    assert_eq!(
        storage
            .find_highest_scanned_height()
            .await
            .map_err(WalletError::from)?,
        None
    );

    anchored
        .is_swapping_boundaries
        .store(false, Ordering::SeqCst);
    assert!(wallet.scan_pending_birthday(&anchored).await?.is_some());
    Ok(())
}

fn birthday() -> BlockHeight {
    BlockHeight::from(BIRTHDAY_HEIGHT)
}

fn prior_to_birthday() -> BlockHeight {
    BlockHeight::from(BIRTHDAY_HEIGHT - 1)
}

fn seed_sealing(temp: &TempWalletPath) -> AgeFileSealing {
    AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()))
}

fn wallet_builder(
    temp: &TempWalletPath,
    network: Network,
) -> zally_wallet::WalletBuilder<AgeFileSealing, Sqlite> {
    Wallet::builder(
        network,
        seed_sealing(temp),
        Sqlite::new(SqliteOptions::for_network(network, temp.db_path())),
    )
}

fn heights(reads: &[BoundaryRead]) -> Vec<(BlockHeight, BlockHeight)> {
    reads
        .iter()
        .map(|read| (read.prior_height, read.end_height))
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BoundaryRead {
    epoch_id: u64,
    prior_height: BlockHeight,
    end_height: BlockHeight,
}

/// Delegates to a shared [`MockChainSource`] under its own history anchor and records how
/// the wallet reads tree states.
struct RecordingChain {
    inner: Arc<MockChainSource>,
    history_anchor: Option<BlockId>,
    is_swapping_boundaries: AtomicBool,
    max_scan_blocks: Option<u32>,
    before_scan: Option<tokio::sync::Barrier>,
    tree_state_reads: Mutex<Vec<BlockHeight>>,
    boundary_reads: Mutex<Vec<BoundaryRead>>,
}

impl RecordingChain {
    fn unanchored(inner: &Arc<MockChainSource>) -> Self {
        Self {
            inner: Arc::clone(inner),
            history_anchor: None,
            is_swapping_boundaries: AtomicBool::new(false),
            max_scan_blocks: None,
            before_scan: None,
            tree_state_reads: Mutex::new(Vec::new()),
            boundary_reads: Mutex::new(Vec::new()),
        }
    }

    fn anchored_at(inner: &Arc<MockChainSource>, anchor_height: BlockHeight) -> Self {
        Self {
            history_anchor: Some(BlockId {
                height: anchor_height,
                hash: inner.handle().block_hash_at(anchor_height),
            }),
            ..Self::unanchored(inner)
        }
    }

    fn tree_state_reads(&self) -> Vec<BlockHeight> {
        self.tree_state_reads.lock().clone()
    }

    fn boundary_reads(&self) -> Vec<BoundaryRead> {
        self.boundary_reads.lock().clone()
    }
}

#[async_trait]
impl ChainSource for RecordingChain {
    fn network(&self) -> Network {
        self.inner.network()
    }

    fn history_anchor(&self) -> Option<BlockId> {
        self.history_anchor
    }

    async fn current_epoch(&self) -> Result<ChainEpoch, ChainSourceError> {
        self.inner.current_epoch().await
    }

    async fn compact_blocks(
        &self,
        chain_epoch: ChainEpoch,
        block_range: BlockHeightRange,
    ) -> Result<CompactBlockStream, ChainSourceError> {
        self.inner.compact_blocks(chain_epoch, block_range).await
    }

    async fn tree_state_at(
        &self,
        chain_epoch: ChainEpoch,
        block_height: BlockHeight,
    ) -> Result<TreeStateArtifact, ChainSourceError> {
        self.tree_state_reads.lock().push(block_height);
        self.inner.tree_state_at(chain_epoch, block_height).await
    }

    async fn scan_boundary_states(
        &self,
        chain_epoch: ChainEpoch,
        prior_height: BlockHeight,
        end_height: BlockHeight,
    ) -> Result<(TreeStateArtifact, TreeStateArtifact), ChainSourceError> {
        self.boundary_reads.lock().push(BoundaryRead {
            epoch_id: chain_epoch.id().value(),
            prior_height,
            end_height,
        });
        if self
            .max_scan_blocks
            .is_some_and(|max| end_height.as_u32() - prior_height.as_u32() > max)
        {
            return Err(ChainSourceError::ScanRangeTooLarge);
        }
        let (prior, end) = self
            .inner
            .scan_boundary_states(chain_epoch, prior_height, end_height)
            .await?;
        if let Some(barrier) = &self.before_scan {
            barrier.wait().await;
        }
        if self.is_swapping_boundaries.load(Ordering::SeqCst) {
            Ok((end, prior))
        } else {
            Ok((prior, end))
        }
    }

    async fn subtree_roots(
        &self,
        chain_epoch: ChainEpoch,
        pool: ShieldedPool,
        start_index: SubtreeIndex,
        max_count: u32,
    ) -> Result<Vec<SubtreeRoot>, ChainSourceError> {
        self.inner
            .subtree_roots(chain_epoch, pool, start_index, max_count)
            .await
    }

    async fn transaction_status(
        &self,
        chain_epoch: ChainEpoch,
        tx_id: TxId,
    ) -> Result<TransactionStatus, ChainSourceError> {
        self.inner.transaction_status(chain_epoch, tx_id).await
    }

    async fn transparent_utxos(
        &self,
        chain_epoch: ChainEpoch,
        script_pub_key_bytes: &[u8],
    ) -> Result<Vec<TransparentUtxo>, ChainSourceError> {
        self.inner
            .transparent_utxos(chain_epoch, script_pub_key_bytes)
            .await
    }

    async fn chain_event_envelopes(
        &self,
        start: ChainEventStreamStart,
    ) -> Result<ChainEventEnvelopeStream, ChainSourceError> {
        self.inner.chain_event_envelopes(start).await
    }

    async fn reorg_window_blocks(&self) -> Result<u32, ChainSourceError> {
        self.inner.reorg_window_blocks().await
    }
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
    #[error("the pending birthday scan reported no scan")]
    BirthdayNotScanned,
}
