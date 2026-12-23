//! A broadcast still pending when the next network upgrade activates is reported as unmineable
//! exactly once, its recorded inputs are released, and its idempotency key then creates one
//! replacement.
//!
//! The wallet runs on a Regtest chain whose next upgrade, NU7 or NU8, activates at height 120.
//! At tip 110 it shields a transparent UTXO through `Wallet::shield_transparent_funds`, which
//! builds a version 6 transaction on the earlier branch that expires after the activation, and
//! records its transparent input as pending. The chain never mines it. Each `Wallet::sync`
//! judges the broadcast at the lower of the scanned height and the settled tip; once the block
//! after that height follows the later branch, the broadcast can never be mined. The wallet
//! flags pending inputs as stale after one millisecond, which must never retire them.

use std::time::Duration;

use parking_lot::Mutex;
use tempfile::TempDir;
use zally_chain::{
    SubmitOutcome, Submitter, SubmitterError, parse_transaction_header, parse_transaction_id,
};
use zally_core::{AccountId, BlockHeight, IdempotencyKey, Network, TxId, Zatoshis};
use zally_keys::{SeedMaterial, SeedSealing as _};
use zally_storage::{Sqlite, SqliteOptions, StorageError, TransparentUtxoRow, WalletStorage as _};
use zally_testkit::{
    InMemorySealing, MockChainSource, MockChainSourceHandle, MockTransactionStatusMode,
};
use zally_wallet::{
    SendOutcome, ShieldTransparentPlan, Wallet, WalletError, WalletEvent, WalletEventStream,
    WalletOptions,
};
use zcash_transparent::address::Script;

use super::ironwood_note_fixtures::UpgradeCrossing;

const UPGRADE_HEIGHT: u32 = 120;
const BUILD_TIP_HEIGHT: u32 = 110;
const ANCHOR_WINDOW_START_HEIGHT: u32 = 100;
const TRANSPARENT_FUNDING_TX_ID: [u8; 32] = [0x77; 32];
const REPLACEMENT_FUNDING_TX_ID: [u8; 32] = [0x78; 32];
/// Blocks the settled tip trails the visible tip by when Zinder's reorg window is 1000.
const SETTLED_LAG_BLOCKS: u32 = 1_000;
const SHIELD_KEY: &str = "shield-before-upgrade";
const TRANSPARENT_UTXO_ZAT: u64 = 1_000_000;
const SHIELDING_THRESHOLD_ZAT: u64 = 1_000;

/// Moves the mock chain to `visible`/`settled` and syncs until the wallet reports no blocks.
async fn sync_to(
    wallet: &Wallet,
    chain: &MockChainSource,
    chain_handle: &MockChainSourceHandle,
    visible: u32,
    settled: u32,
) -> Result<(), TestError> {
    if !chain_handle.set_chain_tips(BlockHeight::from(visible), BlockHeight::from(settled)) {
        return Err(TestError::Fixture("settled tip above visible tip"));
    }
    while wallet.sync(chain).await?.block_count > 0 {}
    Ok(())
}

/// Drains the events already published and returns the broadcasts whose verdict waits,
/// failing if any broadcast was judged unmineable.
async fn withheld_reports(events: &mut WalletEventStream) -> Result<Vec<TxId>, TestError> {
    let mut reports = Vec::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(200), events.next()).await
    {
        if let WalletEvent::PendingBroadcastVerdictWithheld { tx_id, .. } = event {
            reports.push(tx_id);
        } else if let WalletEvent::PendingBroadcastUnmineable { .. } = event {
            return Err(TestError::Fixture(
                "a broadcast was judged unmineable while its verdict should wait",
            ));
        }
    }
    Ok(reports)
}

/// Drains the events already published and returns the unmineable-broadcast reports.
async fn unmineable_reports(events: &mut WalletEventStream) -> Vec<(TxId, String)> {
    let mut reports = Vec::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(200), events.next()).await
    {
        if let WalletEvent::PendingBroadcastUnmineable { tx_id, reason } = event {
            reports.push((tx_id, reason));
        }
    }
    reports
}

/// A wallet on the mock chain, synced to [`BUILD_TIP_HEIGHT`], with one pending shielding
/// broadcast that the chain never mines.
struct PendingShieldingWallet {
    wallet: Wallet,
    account_id: AccountId,
    storage: Sqlite,
    chain: MockChainSource,
    chain_handle: MockChainSourceHandle,
    submitter: AcceptingSubmitter,
    pending_tx_id: TxId,
    /// Holds the wallet database and proving parameters for the wallet's lifetime.
    temp: TempDir,
}

async fn wallet_with_pending_shielding() -> Result<PendingShieldingWallet, TestError> {
    wallet_with_pending_shielding_using(WalletOptions::default()).await
}

/// Same as [`wallet_with_pending_shielding`], with caller-supplied [`WalletOptions`].
async fn wallet_with_pending_shielding_using(
    options: WalletOptions,
) -> Result<PendingShieldingWallet, TestError> {
    wallet_crossing(UpgradeCrossing::Nu6_3ToNu7, options).await
}

/// Same as [`wallet_with_pending_shielding_using`], crossing a caller-supplied upgrade.
async fn wallet_crossing(
    crossing: UpgradeCrossing,
    options: WalletOptions,
) -> Result<PendingShieldingWallet, TestError> {
    let network = crossing.network(UPGRADE_HEIGHT);
    let temp = TempDir::new()?;
    let (spend_bytes, output_bytes) = wagyu_zcash_parameters::load_sapling_parameters();
    let spend_path = temp.path().join(zcash_proofs::SAPLING_SPEND_NAME);
    let output_path = temp.path().join(zcash_proofs::SAPLING_OUTPUT_NAME);
    std::fs::write(&spend_path, spend_bytes)?;
    std::fs::write(&output_path, output_bytes)?;
    let storage = Sqlite::new(
        SqliteOptions::for_network(network, temp.path().join("wallet.db"))
            .with_sapling_proving_parameters(spend_path, output_path),
    );
    let chain = MockChainSource::new(network);
    let chain_handle = chain.handle();
    chain_handle.serve_compact_blocks();
    // Both funding transactions need a usable transparent address within the gap limit.
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|_| TestError::Fixture("invalid fixture seed"))?;
    let sealing = InMemorySealing::new();
    sealing.seal_seed(&seed).await.map_err(WalletError::from)?;
    let (wallet, account_id) = Wallet::builder(network, sealing, storage.clone())
        .with_options(options.with_pending_broadcast_window_ms(1))
        .open_or_create_account(&chain, BlockHeight::from(1))
        .await?;
    sync_block_by_block(
        &wallet,
        &chain,
        &chain_handle,
        ANCHOR_WINDOW_START_HEIGHT,
        BUILD_TIP_HEIGHT,
    )
    .await?;
    record_transparent_utxo(&wallet, &storage, account_id, TRANSPARENT_FUNDING_TX_ID).await?;
    let submitter = AcceptingSubmitter::new(network);
    let pending_tx_id = shield(&wallet, account_id, &submitter).await?.tx_id();
    Ok(PendingShieldingWallet {
        wallet,
        account_id,
        storage,
        chain,
        chain_handle,
        submitter,
        pending_tx_id,
        temp,
    })
}

/// Syncs to `from`, then one block at a time to `to`. A proposal anchors at a checkpoint, and
/// each scanned chunk checkpoints only its last block.
async fn sync_block_by_block(
    wallet: &Wallet,
    chain: &MockChainSource,
    chain_handle: &MockChainSourceHandle,
    from: u32,
    to: u32,
) -> Result<(), TestError> {
    sync_to(wallet, chain, chain_handle, from, from).await?;
    for height in from + 1..=to {
        sync_to(wallet, chain, chain_handle, height, height).await?;
    }
    Ok(())
}

async fn record_transparent_utxo(
    wallet: &Wallet,
    storage: &Sqlite,
    account_id: AccountId,
    funding_tx_id: [u8; 32],
) -> Result<(), TestError> {
    let address = wallet
        .derive_next_address_with_transparent(account_id)
        .await?;
    let transparent = address.transparent().copied().ok_or(TestError::Fixture(
        "derived address has no transparent receiver",
    ))?;
    storage
        .record_transparent_utxos(
            None,
            vec![TransparentUtxoRow::new(
                TxId::from_bytes(funding_tx_id),
                0,
                zatoshis(TRANSPARENT_UTXO_ZAT)?,
                BlockHeight::from(1),
                Script::from(
                    transparent
                        .legacy()
                        .ok_or(TestError::Fixture("the receiver is not a legacy one"))?
                        .script(),
                )
                .0
                .0,
            )],
        )
        .await?;
    Ok(())
}

async fn shield(
    wallet: &Wallet,
    account_id: AccountId,
    submitter: &AcceptingSubmitter,
) -> Result<SendOutcome, TestError> {
    Ok(wallet
        .shield_transparent_funds(ShieldTransparentPlan::new(
            account_id,
            IdempotencyKey::try_from(SHIELD_KEY)
                .map_err(|_| TestError::Fixture("invalid idempotency key"))?,
            zatoshis(SHIELDING_THRESHOLD_ZAT)?,
            submitter,
        ))
        .await?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broadcast_signed_before_nu7_is_reported_once_across_a_long_settled_lag()
-> Result<(), TestError> {
    crossed_broadcast_is_reported_once(UpgradeCrossing::Nu6_3ToNu7).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broadcast_signed_before_nu8_is_reported_once_across_a_long_settled_lag()
-> Result<(), TestError> {
    crossed_broadcast_is_reported_once(UpgradeCrossing::Nu7ToNu8).await
}

async fn crossed_broadcast_is_reported_once(crossing: UpgradeCrossing) -> Result<(), TestError> {
    let PendingShieldingWallet {
        wallet,
        account_id,
        chain,
        chain_handle,
        pending_tx_id,
        temp: _temp,
        ..
    } = wallet_crossing(crossing, WalletOptions::default()).await?;
    assert_eq!(
        pending_inputs_of(&wallet, account_id).await?,
        vec![pending_tx_id],
        "the shielding broadcast records its transparent input"
    );
    let mut events = wallet.observe();
    tokio::time::sleep(Duration::from_millis(10)).await;

    // The chain runs far past the upgrade while the settled tip stays on the last block whose
    // successor is still on the earlier branch, as it does behind Zinder's reorg window.
    let lagging_settled = UPGRADE_HEIGHT - 2;
    sync_to(
        &wallet,
        &chain,
        &chain_handle,
        lagging_settled + SETTLED_LAG_BLOCKS,
        lagging_settled,
    )
    .await?;
    assert_eq!(
        unmineable_reports(&mut events).await,
        [] as [(zally_core::TxId, std::string::String); 0]
    );
    let snapshot = wallet.get_pending_transparent_inputs(account_id).await?;
    assert_eq!(snapshot.inputs.len(), 1, "an old, unjudged input is kept");
    assert!(snapshot.inputs[0].is_stale, "and flagged as stale");

    // The block after the settled tip is the first one of the later upgrade.
    let settled = UPGRADE_HEIGHT - 1;
    sync_to(
        &wallet,
        &chain,
        &chain_handle,
        settled + SETTLED_LAG_BLOCKS,
        settled,
    )
    .await?;
    let reports = unmineable_reports(&mut events).await;
    assert_eq!(reports.len(), 1, "one report for the stale broadcast");
    let (reported_tx_id, reason) = &reports[0];
    assert_eq!(*reported_tx_id, pending_tx_id);
    assert!(
        reason.contains(&format!("{:?}", crossing.branch_before()))
            && reason.contains(&format!("{:?}", crossing.branch_after())),
        "the reason names both consensus branches: {reason}"
    );
    assert!(
        pending_inputs_of(&wallet, account_id).await?.is_empty(),
        "the stale broadcast's recorded inputs are released"
    );

    let caught_up = settled + SETTLED_LAG_BLOCKS + 10;
    sync_to(&wallet, &chain, &chain_handle, caught_up, caught_up).await?;
    assert!(
        unmineable_reports(&mut events).await.is_empty(),
        "a later sync does not report it again"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unmineable_broadcast_frees_its_idempotency_key_for_one_replacement()
-> Result<(), TestError> {
    crossed_broadcast_frees_its_key(UpgradeCrossing::Nu6_3ToNu7).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broadcast_crossing_nu8_frees_its_idempotency_key_for_one_replacement()
-> Result<(), TestError> {
    crossed_broadcast_frees_its_key(UpgradeCrossing::Nu7ToNu8).await
}

async fn crossed_broadcast_frees_its_key(crossing: UpgradeCrossing) -> Result<(), TestError> {
    let PendingShieldingWallet {
        wallet,
        account_id,
        storage,
        chain,
        chain_handle,
        submitter,
        pending_tx_id,
        temp: _temp,
    } = wallet_crossing(crossing, WalletOptions::default()).await?;

    // While the broadcast can still be mined, its key answers with it, submitted again.
    assert_eq!(
        shield(&wallet, account_id, &submitter).await?.tx_id(),
        pending_tx_id
    );
    assert_eq!(submitter.distinct_transaction_count(), 1);

    let mut events = wallet.observe();
    let settled = UPGRADE_HEIGHT - 1;
    sync_to(&wallet, &chain, &chain_handle, settled + 6, settled).await?;
    assert_eq!(unmineable_reports(&mut events).await.len(), 1);

    // The unmineable broadcast's own input stays excluded by librustzcash until its expiry,
    // so the replacement shields a second UTXO.
    record_transparent_utxo(&wallet, &storage, account_id, REPLACEMENT_FUNDING_TX_ID).await?;
    sync_block_by_block(&wallet, &chain, &chain_handle, settled + 7, settled + 11).await?;

    let (first_retry, second_retry) = tokio::join!(
        shield(&wallet, account_id, &submitter),
        shield(&wallet, account_id, &submitter),
    );
    let replacement_tx_id = first_retry?.tx_id();
    assert_ne!(replacement_tx_id, pending_tx_id);
    assert_eq!(
        second_retry?.tx_id(),
        replacement_tx_id,
        "a concurrent retry with the same key gets the same replacement"
    );
    assert_eq!(
        submitter.distinct_transaction_count(),
        2,
        "the concurrent retries broadcast one replacement"
    );
    let replacement_bytes = submitter
        .last_submission()
        .ok_or(TestError::Fixture("no replacement was submitted"))?;
    assert_eq!(
        parse_transaction_header(&replacement_bytes)
            .map_err(|_| TestError::Fixture("replacement does not parse"))?
            .consensus_branch_id(),
        Some(crossing.branch_after())
    );

    assert_eq!(
        shield(&wallet, account_id, &submitter).await?.tx_id(),
        replacement_tx_id,
        "the key answers with the pending replacement"
    );
    assert_eq!(submitter.distinct_transaction_count(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sync_without_a_driver_holds_verdicts_under_a_shallow_source_reorg_window()
-> Result<(), TestError> {
    let PendingShieldingWallet {
        wallet,
        account_id,
        storage,
        chain,
        chain_handle,
        submitter,
        pending_tx_id,
        temp: _temp,
    } = wallet_with_pending_shielding().await?;
    chain_handle.set_reorg_window_blocks(100);
    let mut events = wallet.observe();
    let settled = UPGRADE_HEIGHT - 1;
    sync_to(&wallet, &chain, &chain_handle, settled + 6, settled).await?;
    assert!(
        unmineable_reports(&mut events).await.is_empty(),
        "a sync that read a shallow source window judges nothing unmineable"
    );
    let shield_key = IdempotencyKey::try_from(SHIELD_KEY)
        .map_err(|_| TestError::Fixture("invalid idempotency key"))?;
    assert_eq!(
        storage.find_idempotent_submission(&shield_key).await?,
        Some(pending_tx_id)
    );
    record_transparent_utxo(&wallet, &storage, account_id, REPLACEMENT_FUNDING_TX_ID).await?;
    let refused = wallet
        .shield_transparent_funds(ShieldTransparentPlan::new(
            account_id,
            IdempotencyKey::try_from("shield-under-shallow-window")
                .map_err(|_| TestError::Fixture("invalid idempotency key"))?,
            zatoshis(SHIELDING_THRESHOLD_ZAT)?,
            &submitter,
        ))
        .await;
    assert!(
        matches!(
            refused,
            Err(WalletError::SourceReorgWindowTooShallow {
                reorg_window_blocks: 100,
                ..
            })
        ),
        "a sync that read a shallow source window refuses new spends: {refused:?}"
    );

    chain_handle.set_reorg_window_blocks(1_000);
    wallet.sync(&chain).await?;
    let reports = unmineable_reports(&mut events).await;
    assert_eq!(
        reports.iter().map(|(tx_id, _)| *tx_id).collect::<Vec<_>>(),
        vec![pending_tx_id],
        "the next sync reads the raised window and judges the broadcast"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verdict_the_source_cannot_check_waits_and_is_reported_once() -> Result<(), TestError> {
    let PendingShieldingWallet {
        wallet,
        storage,
        chain,
        chain_handle,
        pending_tx_id,
        temp: _temp,
        ..
    } = wallet_with_pending_shielding().await?;
    chain_handle.set_transaction_status_mode(MockTransactionStatusMode::CapabilityMissing);
    let mut events = wallet.observe();
    let settled = UPGRADE_HEIGHT - 1;
    sync_to(&wallet, &chain, &chain_handle, settled + 6, settled).await?;
    wallet.sync(&chain).await?;

    assert_eq!(
        withheld_reports(&mut events).await?,
        vec![pending_tx_id],
        "every pass withholds the verdict, and the wallet reports it once"
    );
    assert_eq!(
        storage.find_idempotent_submission(&shield_key()?).await?,
        Some(pending_tx_id)
    );

    chain_handle.set_transaction_status_mode(MockTransactionStatusMode::Canonical);
    wallet.sync(&chain).await?;
    let reports = unmineable_reports(&mut events).await;
    assert_eq!(
        reports.iter().map(|(tx_id, _)| *tx_id).collect::<Vec<_>>(),
        vec![pending_tx_id],
        "the verdict runs once the source can check the broadcast"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_absence_the_source_cannot_prove_never_frees_the_key() -> Result<(), TestError> {
    let PendingShieldingWallet {
        wallet,
        storage,
        chain,
        chain_handle,
        pending_tx_id,
        temp: _temp,
        ..
    } = wallet_with_pending_shielding().await?;
    chain_handle.set_transaction_status_mode(MockTransactionStatusMode::HistoryFrom {
        first_available_height: BlockHeight::from(ANCHOR_WINDOW_START_HEIGHT),
    });
    let mut events = wallet.observe();
    let settled = UPGRADE_HEIGHT - 1;
    sync_to(&wallet, &chain, &chain_handle, settled + 6, settled).await?;
    wallet.sync(&chain).await?;

    let mut withheld = Vec::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(200), events.next()).await
    {
        if let WalletEvent::PendingBroadcastVerdictWithheld { tx_id, reason } = event {
            withheld.push((tx_id, reason));
        } else if let WalletEvent::PendingBroadcastUnmineable { .. } = event {
            return Err(TestError::Fixture(
                "an absence the source cannot prove judged a broadcast unmineable",
            ));
        }
    }
    let [(withheld_tx_id, reason)] = withheld.as_slice() else {
        return Err(TestError::Fixture("expected exactly one withheld verdict"));
    };
    assert_eq!(*withheld_tx_id, pending_tx_id);
    assert!(
        reason.contains("history starts at height 100"),
        "the withheld verdict names the source's history floor: {reason}"
    );
    assert_eq!(
        storage.find_idempotent_submission(&shield_key()?).await?,
        Some(pending_tx_id),
        "an unprovable absence frees nothing"
    );

    chain_handle.set_transaction_status_mode(MockTransactionStatusMode::Canonical);
    wallet.sync(&chain).await?;
    let reports = unmineable_reports(&mut events).await;
    assert_eq!(
        reports.iter().map(|(tx_id, _)| *tx_id).collect::<Vec<_>>(),
        vec![pending_tx_id],
        "the verdict runs once a source with complete history reports the broadcast absent"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_status_lookup_neither_hangs_the_sync_nor_frees_the_key() -> Result<(), TestError> {
    let PendingShieldingWallet {
        wallet,
        storage,
        chain,
        chain_handle,
        pending_tx_id,
        temp: _temp,
        ..
    } = wallet_with_pending_shielding_using(
        WalletOptions::default().with_source_lookup_timeout_ms(200),
    )
    .await?;
    chain_handle.set_transaction_status_mode(MockTransactionStatusMode::Hanging);
    let mut events = wallet.observe();
    let settled = UPGRADE_HEIGHT - 1;
    tokio::time::timeout(
        Duration::from_mins(1),
        sync_to(&wallet, &chain, &chain_handle, settled + 6, settled),
    )
    .await
    .map_err(|_| TestError::Fixture("a hung status lookup hung the sync"))??;

    assert_eq!(withheld_reports(&mut events).await?, vec![pending_tx_id]);
    assert_eq!(
        storage.find_idempotent_submission(&shield_key()?).await?,
        Some(pending_tx_id),
        "a lookup that never answers frees nothing"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verdict_waits_for_a_source_epoch_that_covers_the_judged_height() -> Result<(), TestError>
{
    let PendingShieldingWallet {
        wallet,
        chain,
        chain_handle,
        pending_tx_id,
        temp: _temp,
        ..
    } = wallet_with_pending_shielding().await?;
    let mut events = wallet.observe();
    let settled = UPGRADE_HEIGHT - 1;
    // The wallet records the settled tip while the source cannot check the broadcast.
    chain_handle.set_transaction_status_mode(MockTransactionStatusMode::CapabilityMissing);
    sync_to(&wallet, &chain, &chain_handle, settled + 6, settled).await?;
    assert_eq!(withheld_reports(&mut events).await?, vec![pending_tx_id]);

    // The source can check it now, but serves an epoch that ends below the judged height,
    // as a lagging replica would.
    chain_handle.set_transaction_status_mode(MockTransactionStatusMode::Canonical);
    if !chain_handle.set_chain_tips(
        BlockHeight::from(settled - 4),
        BlockHeight::from(settled - 9),
    ) {
        return Err(TestError::Fixture("settled tip above visible tip"));
    }
    let _ = wallet.scan_queued_range(&chain).await?;
    assert!(
        unmineable_reports(&mut events).await.is_empty(),
        "a lookup no epoch covering the judged height backs judges nothing"
    );

    if !chain_handle.set_chain_tips(BlockHeight::from(settled + 6), BlockHeight::from(settled)) {
        return Err(TestError::Fixture("settled tip above visible tip"));
    }
    let _ = wallet.scan_queued_range(&chain).await?;
    let reports = unmineable_reports(&mut events).await;
    assert_eq!(
        reports.iter().map(|(tx_id, _)| *tx_id).collect::<Vec<_>>(),
        vec![pending_tx_id],
        "the verdict runs once the source attests an epoch that covers the judged height"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shallow_source_window_a_sync_read_lifts_once_the_source_meets_the_minimum()
-> Result<(), TestError> {
    let PendingShieldingWallet {
        wallet,
        account_id,
        storage,
        chain,
        chain_handle,
        submitter,
        pending_tx_id,
        temp: _temp,
    } = wallet_with_pending_shielding().await?;
    chain_handle.set_reorg_window_blocks(100);
    let mut events = wallet.observe();
    let settled = UPGRADE_HEIGHT - 1;
    sync_to(&wallet, &chain, &chain_handle, settled + 6, settled).await?;
    record_transparent_utxo(&wallet, &storage, account_id, REPLACEMENT_FUNDING_TX_ID).await?;
    let replacement_key = IdempotencyKey::try_from("shield-after-window-lifts")
        .map_err(|_| TestError::Fixture("invalid idempotency key"))?;
    let shield_replacement = || {
        wallet.shield_transparent_funds(ShieldTransparentPlan::new(
            account_id,
            replacement_key.clone(),
            zatoshis(SHIELDING_THRESHOLD_ZAT).unwrap_or(Zatoshis::zero()),
            &submitter,
        ))
    };
    assert!(
        matches!(
            shield_replacement().await,
            Err(WalletError::SourceReorgWindowTooShallow { .. })
        ),
        "a sync that read a shallow source window refuses new spends"
    );

    // Nothing is left to judge, so no verdict reads the window again.
    storage
        .release_pending_submission(vec![pending_tx_id])
        .await?;
    chain_handle.set_reorg_window_blocks(1_000);
    wallet.sync(&chain).await?;

    let mut is_sufficient_reported = false;
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(200), events.next()).await
    {
        is_sufficient_reported |= matches!(event, WalletEvent::SourceReorgWindowSufficient { .. });
    }
    assert!(
        is_sufficient_reported,
        "the next sync reads the raised window and reports it sufficient"
    );
    let shielded = shield_replacement().await;
    assert!(
        shielded.is_ok(),
        "spends resume once the source meets the minimum: {shielded:?}"
    );
    Ok(())
}

fn shield_key() -> Result<IdempotencyKey, TestError> {
    IdempotencyKey::try_from(SHIELD_KEY).map_err(|_| TestError::Fixture("invalid idempotency key"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_syncs_report_an_unmineable_broadcast_once() -> Result<(), TestError> {
    let PendingShieldingWallet {
        wallet,
        chain,
        chain_handle,
        pending_tx_id,
        temp: _temp,
        ..
    } = wallet_with_pending_shielding().await?;
    let mut events = wallet.observe();
    let settled = UPGRADE_HEIGHT - 1;
    if !chain_handle.set_chain_tips(BlockHeight::from(settled + 6), BlockHeight::from(settled)) {
        return Err(TestError::Fixture("settled tip above visible tip"));
    }
    let (first, second, third) = tokio::join!(
        wallet.sync(&chain),
        wallet.sync(&chain),
        wallet.sync(&chain)
    );
    first?;
    second?;
    third?;
    sync_to(&wallet, &chain, &chain_handle, settled + 6, settled).await?;
    let reports = unmineable_reports(&mut events).await;
    assert_eq!(
        reports.iter().map(|(tx_id, _)| *tx_id).collect::<Vec<_>>(),
        vec![pending_tx_id],
        "concurrent syncs must report the unmineable broadcast exactly once"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_birthday_rebuild_keeps_judging_an_in_flight_broadcast() -> Result<(), TestError> {
    let PendingShieldingWallet {
        wallet,
        storage,
        chain,
        chain_handle,
        pending_tx_id,
        temp: _temp,
        ..
    } = wallet_with_pending_shielding().await?;
    wallet.reset_to_birthday(&chain).await?;
    let shield_key = IdempotencyKey::try_from(SHIELD_KEY)
        .map_err(|_| TestError::Fixture("invalid idempotency key"))?;
    assert_eq!(
        storage.find_idempotent_submission(&shield_key).await?,
        Some(pending_tx_id),
        "the rebuild keeps the in-flight broadcast's key"
    );

    let mut events = wallet.observe();
    let settled = UPGRADE_HEIGHT - 1;
    sync_to(&wallet, &chain, &chain_handle, settled + 6, settled).await?;
    let reports = unmineable_reports(&mut events).await;
    assert_eq!(
        reports.iter().map(|(tx_id, _)| *tx_id).collect::<Vec<_>>(),
        vec![pending_tx_id],
        "the rebuilt wallet must still judge the in-flight broadcast"
    );
    assert_eq!(
        storage.find_idempotent_submission(&shield_key).await?,
        None,
        "the verdict frees the key after the rebuild"
    );
    Ok(())
}

/// Accepts every transaction and echoes its canonical transaction ID, as a node does.
struct AcceptingSubmitter {
    network: Network,
    submitted: Mutex<Vec<Vec<u8>>>,
}

impl AcceptingSubmitter {
    fn new(network: Network) -> Self {
        Self {
            network,
            submitted: Mutex::new(Vec::new()),
        }
    }

    /// Number of distinct transactions submitted; a retry submits the same bytes again.
    fn distinct_transaction_count(&self) -> usize {
        let submitted = self.submitted.lock().clone();
        let mut distinct: Vec<Vec<u8>> = Vec::new();
        for raw_tx in submitted {
            if !distinct.contains(&raw_tx) {
                distinct.push(raw_tx);
            }
        }
        distinct.len()
    }

    fn last_submission(&self) -> Option<Vec<u8>> {
        self.submitted.lock().last().cloned()
    }
}

#[async_trait::async_trait]
impl Submitter for AcceptingSubmitter {
    fn network(&self) -> Network {
        self.network
    }

    async fn submit(&self, raw_tx: &[u8]) -> Result<SubmitOutcome, SubmitterError> {
        let tx_id =
            parse_transaction_id(raw_tx).map_err(|err| SubmitterError::RequestRejected {
                reason: err.to_string(),
            })?;
        self.submitted.lock().push(raw_tx.to_vec());
        Ok(SubmitOutcome::Accepted { tx_id })
    }
}

async fn pending_inputs_of(
    wallet: &Wallet,
    account_id: AccountId,
) -> Result<Vec<TxId>, WalletError> {
    Ok(wallet
        .get_pending_transparent_inputs(account_id)
        .await?
        .inputs
        .into_iter()
        .map(|input| input.broadcast_tx_id)
        .collect())
}

fn zatoshis(zat: u64) -> Result<Zatoshis, TestError> {
    Zatoshis::try_from(zat).map_err(|_| TestError::Fixture("zatoshis out of range"))
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("fixture error: {0}")]
    Fixture(&'static str),
}
