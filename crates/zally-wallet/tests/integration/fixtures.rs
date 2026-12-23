//! Shared fixture for the integration tests.
//!
//! Every T1 test sets up the same wallet shape: a temp directory holding an age-sealed seed
//! and a sqlite wallet store, a regtest mock chain source, and a fresh wallet rooted at
//! birthday height 1. `create_test_wallet` lifts this boilerplate out of every test so the
//! tests focus on the behaviour they assert. `wait_for_snapshot` lifts the driver-snapshot
//! polling shared by the sync-driver tests, and `capture_sync_events` lifts the `zally::sync`
//! tracing capture those tests assert lifecycle transitions against.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use sapling::MerklePath;
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::layer::SubscriberExt as _;
use zally_core::{BlockHeight, Network};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions, SealingError, SeedMaterial, SeedSealing};
use zally_pczt::PcztBytes;
use zally_storage::{Sqlite, SqliteOptions};
use zally_testkit::{InMemorySealing, MockChainSource, TempWalletPath};
use zally_wallet::{SyncSnapshot, SyncSnapshotStream, Wallet, WalletError, WalletOptions};

/// Result of a [`create_test_wallet`] fixture.
///
/// Holds the temp directory alongside the wallet so the storage file outlives the test (the
/// temp dir is RAII; dropping it deletes the wallet on disk).
pub(crate) struct TestWalletFixture {
    pub temp: TempWalletPath,
    pub wallet: Wallet,
    pub account_id: zally_core::AccountId,
}

/// Constructs a fresh wallet at birthday height 1 on a temp regtest store with default
/// [`WalletOptions`].
pub(crate) async fn create_test_wallet() -> Result<TestWalletFixture, TestWalletError> {
    Ok(create_test_wallet_with_options(WalletOptions::default())
        .await?
        .0)
}

/// Same as [`create_test_wallet`], and also returns the wallet's storage handle.
///
/// Tests that read or seed the ledger directly share this handle instead of opening another,
/// because the database admits one writer.
pub(crate) async fn create_test_wallet_with_storage()
-> Result<(TestWalletFixture, Sqlite), TestWalletError> {
    create_test_wallet_with_options(WalletOptions::default()).await
}

/// Same as [`create_test_wallet_with_storage`] but with caller-supplied [`WalletOptions`].
/// Used by tests that need a non-default pending-broadcast window.
pub(crate) async fn create_test_wallet_with_options(
    options: WalletOptions,
) -> Result<(TestWalletFixture, Sqlite), TestWalletError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let chain = MockChainSource::new(network);
    let (wallet, account_id, _mnemonic) = Wallet::builder(network, sealing, storage.clone())
        .with_options(options)
        .create(&chain, BlockHeight::from(1))
        .await?;
    Ok((
        TestWalletFixture {
            temp,
            wallet,
            account_id,
        },
        storage,
    ))
}

/// `pczt` with the Sapling witness `current` replaced by `replacement`, or `None` unless the
/// PCZT encodes `current` exactly once.
///
/// The PCZT Updater refuses a witness that contradicts its spend, so a test that needs one, as
/// another party could send it, edits the encoding.
pub(crate) fn with_sapling_witness_replaced(
    pczt: &PcztBytes,
    current: &MerklePath,
    replacement: &MerklePath,
) -> Option<PcztBytes> {
    let current = encoded_sapling_witness(current)?;
    let replacement = encoded_sapling_witness(replacement)?;
    let mut encoded = pczt.as_bytes().to_vec();
    let mut starts = encoded
        .windows(current.len())
        .enumerate()
        .filter_map(|(start, window)| (window == current).then_some(start));
    let (start, None) = (starts.next()?, starts.next()) else {
        return None;
    };
    encoded[start..start + current.len()].copy_from_slice(&replacement);
    Some(PcztBytes::from_serialized(encoded, pczt.network()))
}

/// The position, which takes one byte below 128, and then the path from the leaf up.
fn encoded_sapling_witness(witness: &MerklePath) -> Option<Vec<u8>> {
    let position = u8::try_from(u64::from(witness.position()))
        .ok()
        .filter(|position| *position < 128)?;
    Some(
        std::iter::once(position)
            .chain(
                witness
                    .path_elems()
                    .iter()
                    .flat_map(sapling::Node::to_bytes),
            )
            .collect(),
    )
}

/// In-memory [`SeedSealing`] that counts unseal attempts and can refuse them.
///
/// Clones share the sealed seed and the counters, so a test keeps one handle after moving
/// another into a wallet.
#[derive(Clone)]
pub(crate) struct CountingSealing {
    sealing: Arc<InMemorySealing>,
    unseal_attempt_count: Arc<AtomicUsize>,
    is_unsealing_refused: Arc<AtomicBool>,
}

impl CountingSealing {
    pub(crate) fn new() -> Self {
        Self {
            sealing: Arc::new(InMemorySealing::new()),
            unseal_attempt_count: Arc::new(AtomicUsize::new(0)),
            is_unsealing_refused: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Number of `unseal_seed` calls so far, refused ones included.
    pub(crate) fn unseal_attempt_count(&self) -> usize {
        self.unseal_attempt_count.load(Ordering::SeqCst)
    }

    /// Fails every later `unseal_seed` call.
    pub(crate) fn refuse_unsealing(&self) {
        self.is_unsealing_refused.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl SeedSealing for CountingSealing {
    async fn seal_seed(&self, seed: &SeedMaterial) -> Result<(), SealingError> {
        self.sealing.seal_seed(seed).await
    }

    async fn unseal_seed(&self) -> Result<SeedMaterial, SealingError> {
        self.unseal_attempt_count.fetch_add(1, Ordering::SeqCst);
        if self.is_unsealing_refused.load(Ordering::SeqCst) {
            return Err(SealingError::ReadFailed {
                reason: "unsealing refused by the test".to_owned(),
            });
        }
        self.sealing.unseal_seed().await
    }
}

/// Error type returned by the fixture. Captures every error class a test setup can hit.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TestWalletError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
}

/// Longest any test waits for a sync-driver snapshot before failing.
///
/// A ceiling on liveness, not a speed requirement: a loaded host can take far longer than an
/// idle one to rebuild and rescan.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_mins(1);

/// Waits for the first snapshot satisfying `predicate`, bounded by [`SNAPSHOT_TIMEOUT`].
pub(crate) async fn wait_for_snapshot(
    snapshots: &mut SyncSnapshotStream,
    mut predicate: impl FnMut(&SyncSnapshot) -> bool,
) -> Result<SyncSnapshot, SnapshotWaitError> {
    tokio::time::timeout(SNAPSHOT_TIMEOUT, async {
        while let Some(snapshot) = snapshots.next().await {
            if predicate(&snapshot) {
                return Ok(snapshot);
            }
        }
        Err(SnapshotWaitError::StreamClosed)
    })
    .await
    .map_err(|_elapsed| SnapshotWaitError::Timeout)?
}

/// Error returned by [`wait_for_snapshot`].
#[derive(Debug, thiserror::Error)]
pub(crate) enum SnapshotWaitError {
    #[error("sync snapshot stream closed")]
    StreamClosed,
    #[error("timed out waiting for sync snapshot")]
    Timeout,
}

/// Records every `zally::sync` tracing event for as long as the returned guard is held.
pub(crate) fn capture_sync_events() -> (DefaultGuard, SyncEventLog) {
    let log = SyncEventLog(Arc::new(Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::registry().with(CaptureLayer { log: log.clone() });
    (tracing::subscriber::set_default(subscriber), log)
}

/// Rendered `zally::sync` events captured by [`capture_sync_events`].
#[derive(Clone)]
pub(crate) struct SyncEventLog(Arc<Mutex<Vec<String>>>);

impl SyncEventLog {
    /// Whether any captured event rendering contains `needle`.
    pub(crate) fn contains(&self, needle: &str) -> bool {
        self.0.lock().iter().any(|event| event.contains(needle))
    }
}

struct CaptureLayer {
    log: SyncEventLog,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CaptureLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() != "zally::sync" {
            return;
        }
        let mut rendered = String::new();
        event.record(&mut StringVisitor { buf: &mut rendered });
        self.log.0.lock().push(rendered);
    }
}

struct StringVisitor<'a> {
    buf: &'a mut String,
}

impl tracing::field::Visit for StringVisitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, field_value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        let _ = write!(self.buf, "{}={:?} ", field.name(), field_value);
    }

    fn record_str(&mut self, field: &tracing::field::Field, field_value: &str) {
        use std::fmt::Write as _;
        let _ = write!(self.buf, "{}={} ", field.name(), field_value);
    }
}
