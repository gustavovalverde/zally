//! A chain source whose visible tip stops moving halts the sync driver and the wallet's new
//! spends, and both resume once the tip moves, through a chain event or a fresh epoch read.
//!
//! Wallet events report entering and leaving the halt.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::watch;
use zally_chain::{
    BlockHeightRange, ChainEpoch, ChainEventEnvelopeStream, ChainEventStreamStart, ChainSource,
    ChainSourceError, CompactBlockStream, MinedTransaction, ShieldedPool, SubtreeIndex,
    SubtreeRoot, TransactionStatus, TransparentUtxo,
};
use zally_core::{BlockHeight, IdempotencyKey, Network, TreeStateArtifact, TxId, Zatoshis};
use zally_storage::WalletStorage as _;
use zally_testkit::{MockChainSource, MockSubmitter};

use zally_wallet::{
    SendOutcome, ShieldTransparentPlan, SourceHalt, SyncDriver, SyncDriverPhase, SyncHandle,
    SyncSnapshot, WalletError, WalletEvent, WalletEventStream,
};

use super::reorg_fixtures::{
    ChainWallet, FixtureError, chain_wallet, fast_driver_options, start_driver, try_shielding,
    wait_for_driver,
};

const STALL_LIMIT_MS: u64 = 2_000;
const EVENT_TIMEOUT: Duration = Duration::from_secs(30);

async fn shield_with_key(
    base: &ChainWallet,
    key: IdempotencyKey,
) -> Result<SendOutcome, WalletError> {
    let submitter = MockSubmitter::accepting(base.network);
    let threshold =
        Zatoshis::try_from(1_000_u64).map_err(|err| WalletError::PaymentRequestParseFailed {
            reason: err.to_string(),
        })?;
    base.wallet
        .shield_transparent_funds(ShieldTransparentPlan::new(
            base.account_id,
            key,
            threshold,
            &submitter,
        ))
        .await
}

fn is_halted_at(snapshot: &SyncSnapshot, height: u32) -> bool {
    matches!(
        snapshot.phase,
        SyncDriverPhase::SourceHalted {
            cause: SourceHalt::VisibleTipStalled { visible_tip_height, .. },
            ..
        } if visible_tip_height == BlockHeight::from(height)
    )
}

fn is_caught_up_at(snapshot: &SyncSnapshot, height: u32) -> bool {
    snapshot.phase == SyncDriverPhase::Waiting
        && snapshot.scanned_height == Some(BlockHeight::from(height))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_source_halts_spends_until_its_tip_moves() -> Result<(), FixtureError> {
    let base = chain_wallet(10).await?;
    let gate = StallProbeGate::holding_at(Arc::clone(&base.chain), 10);
    let handle = gate.start_driver(&base)?;
    let mut seen = Vec::new();
    wait_for_driver(&handle, &mut seen, |snapshot| is_caught_up_at(snapshot, 10)).await?;
    assert!(
        !matches!(
            try_shielding(&base).await?,
            WalletError::ChainSourceHalted { .. }
        ),
        "a following source must not refuse spends"
    );

    gate.release();
    let halted = wait_for_driver(&handle, &mut seen, |snapshot| is_halted_at(snapshot, 10)).await?;
    assert!(
        halted
            .last_fault
            .is_some_and(|fault| fault.reason.contains("stalled at height 10")),
        "the snapshot must carry the halt cause"
    );
    assert!(matches!(
        try_shielding(&base).await?,
        WalletError::ChainSourceHalted {
            cause: SourceHalt::VisibleTipStalled { .. }
        }
    ));
    let bound_key = IdempotencyKey::try_from("shield-bound-before-halt".to_owned())
        .map_err(|_| FixtureError::Fixture("idempotency key"))?;
    let bound_tx_id = TxId::from_bytes([0x5b; 32]);
    base.storage
        .record_idempotent_submission(bound_key.clone(), bound_tx_id)
        .await?;
    assert_eq!(
        shield_with_key(&base, bound_key).await?.tx_id(),
        bound_tx_id,
        "a key that already names a transaction answers with it while new spends are refused"
    );

    gate.hold_at(11);
    if !base
        .chain_handle
        .set_chain_tips(BlockHeight::from(11), BlockHeight::from(11))
    {
        return Err(FixtureError::Fixture("settled tip above visible tip"));
    }
    wait_for_driver(&handle, &mut seen, |snapshot| is_caught_up_at(snapshot, 11)).await?;
    assert!(
        !matches!(
            try_shielding(&base).await?,
            WalletError::ChainSourceHalted { .. }
        ),
        "a tip that moved without an event must resume spends"
    );

    gate.release();
    wait_for_driver(&handle, &mut seen, |snapshot| is_halted_at(snapshot, 11)).await?;
    gate.hold_at(12);
    base.chain_handle.advance_tip(BlockHeight::from(12));
    wait_for_driver(&handle, &mut seen, |snapshot| is_caught_up_at(snapshot, 12)).await?;
    assert!(
        !matches!(
            try_shielding(&base).await?,
            WalletError::ChainSourceHalted { .. }
        ),
        "a chain event must resume spends"
    );
    gate.close_driver(handle).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_a_halted_driver_lifts_the_spend_refusal() -> Result<(), FixtureError> {
    let base = chain_wallet(10).await?;
    let handle = start_driver(
        &base.wallet,
        &base.chain,
        None,
        fast_driver_options().with_visible_tip_stall_limit_ms(Some(STALL_LIMIT_MS)),
    )?;
    let mut seen = Vec::new();
    wait_for_driver(&handle, &mut seen, |snapshot| is_halted_at(snapshot, 10)).await?;
    handle.close().await?;
    assert!(
        !matches!(
            try_shielding(&base).await?,
            WalletError::ChainSourceHalted { .. }
        ),
        "no driver is left to lift the refusal, so closing it must"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wallet_reports_entering_and_leaving_a_source_halt() -> Result<(), FixtureError> {
    let base = chain_wallet(10).await?;
    let mut events = base.wallet.observe();
    let handle = start_driver(
        &base.wallet,
        &base.chain,
        None,
        fast_driver_options().with_visible_tip_stall_limit_ms(Some(STALL_LIMIT_MS)),
    )?;

    let halted = next_source_halt_event(&mut events).await?;
    assert!(
        matches!(
            halted,
            WalletEvent::SourceHalted {
                cause: SourceHalt::VisibleTipStalled { visible_tip_height, .. },
                ..
            } if visible_tip_height == BlockHeight::from(10)
        ),
        "entering the halt is reported with its cause: {halted:?}"
    );
    base.chain_handle.advance_tip(BlockHeight::from(11));
    assert_eq!(
        next_source_halt_event(&mut events).await?,
        WalletEvent::SourceRecovered,
        "leaving the halt is reported"
    );
    handle.close().await?;
    Ok(())
}

/// Waits for the next [`WalletEvent::SourceHalted`] or [`WalletEvent::SourceRecovered`].
async fn next_source_halt_event(
    events: &mut WalletEventStream,
) -> Result<WalletEvent, FixtureError> {
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while let Some(event) = events.next().await {
            if matches!(
                event,
                WalletEvent::SourceHalted { .. } | WalletEvent::SourceRecovered
            ) {
                return Ok(event);
            }
        }
        Err(FixtureError::Fixture("the wallet event stream closed"))
    })
    .await
    .map_err(|_elapsed| FixtureError::Fixture("timed out waiting for a source halt event"))?
}

/// A mock chain source whose epoch reads wait while the driver is caught up at a held height.
///
/// Once caught up, the driver's only epoch read is the stall probe, the one read that can
/// halt it. Holding that read keeps a spend check between the tip moving and the stall limit
/// passing, however long the test takes to reach it.
struct StallProbeGate {
    inner: Arc<MockChainSource>,
    held_height: watch::Sender<Option<u32>>,
    driver: Mutex<Option<Arc<SyncHandle>>>,
}

impl StallProbeGate {
    fn holding_at(inner: Arc<MockChainSource>, height: u32) -> Arc<Self> {
        Arc::new(Self {
            inner,
            held_height: watch::Sender::new(Some(height)),
            driver: Mutex::new(None),
        })
    }

    fn start_driver(self: &Arc<Self>, base: &ChainWallet) -> Result<Arc<SyncHandle>, FixtureError> {
        let chain_source: Arc<dyn ChainSource> = Arc::clone(self) as Arc<dyn ChainSource>;
        let handle = Arc::new(
            SyncDriver::new(
                base.wallet.clone(),
                chain_source,
                fast_driver_options().with_visible_tip_stall_limit_ms(Some(STALL_LIMIT_MS)),
            )?
            .sync_continuously(),
        );
        *self.driver.lock() = Some(Arc::clone(&handle));
        self.held_height.send_modify(|_| {});
        Ok(handle)
    }

    fn hold_at(&self, height: u32) {
        self.held_height.send_replace(Some(height));
    }

    fn release(&self) {
        self.held_height.send_replace(None);
    }

    async fn close_driver(&self, handle: Arc<SyncHandle>) -> Result<(), FixtureError> {
        self.release();
        drop(self.driver.lock().take());
        let handle = Arc::into_inner(handle)
            .ok_or(FixtureError::Fixture("the driver handle is still shared"))?;
        handle.close().await?;
        Ok(())
    }

    /// Holds reads from the driver's start until its handle is recorded, so a probe never
    /// slips past a gate that cannot yet read the driver's phase.
    fn holds_epoch_reads(&self) -> bool {
        let Some(height) = *self.held_height.borrow() else {
            return false;
        };
        self.driver
            .lock()
            .as_ref()
            .is_none_or(|handle| is_caught_up_at(&handle.status_snapshot(), height))
    }
}

#[async_trait::async_trait]
impl ChainSource for StallProbeGate {
    fn network(&self) -> Network {
        self.inner.network()
    }

    async fn current_epoch(&self) -> Result<ChainEpoch, ChainSourceError> {
        let mut held_height = self.held_height.subscribe();
        while self.holds_epoch_reads() {
            if held_height.changed().await.is_err() {
                break;
            }
        }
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
        self.inner.tree_state_at(chain_epoch, block_height).await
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

    async fn mined_transaction(
        &self,
        chain_epoch: ChainEpoch,
        tx_id: TxId,
    ) -> Result<Option<MinedTransaction>, ChainSourceError> {
        self.inner.mined_transaction(chain_epoch, tx_id).await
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
