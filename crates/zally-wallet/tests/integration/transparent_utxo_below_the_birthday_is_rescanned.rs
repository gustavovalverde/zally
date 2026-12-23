//! A transparent UTXO found below the wallet birthday lowers the birthday to its height.
//!
//! `zcash_client_sqlite` then queues every block from the new birthday up to the old one. The
//! fully scanned height drops below the new birthday until a sync scans those blocks. The
//! history lists nothing past that height, while the shielded note above stays spendable.
//!
//! No note is spendable while blocks near the tip wait for a scan. That happens when the old
//! birthday was near the tip, and when several blocks arrive between two sync steps.

use zally_chain::ChainSourceError;
use zally_core::{BlockHeight, PaymentRecipient, TransparentGapLimit, TxId};
use zally_wallet::{
    ProposalPlan, ProposalRejectionKind, TransactionHistoryPage, TransactionHistoryRequest,
    WalletError, WalletOptions,
};

use super::ironwood_note_fixtures::foreign_sapling_address;
use super::reorg_fixtures::{
    ChainWallet, FixtureError, chain_wallet_from_birthday, fund_chain_wallet,
    regtest_with_nu7_from_height_one, restored_chain_wallet, serve_transparent_utxo_worth,
    sync_to_tip,
};

const BIRTHDAY_HEIGHT: u32 = 1_500;
/// More than one sync chunk below [`BIRTHDAY_HEIGHT`].
const EARLY_UTXO_HEIGHT: u32 = 300;
const EARLY_UTXO_TX_ID: [u8; 32] = [0x3e; 32];
const PRE_FUNDING_TIP_HEIGHT: u32 = BIRTHDAY_HEIGHT + 210;
/// Gives the shielded note the ten confirmations an untrusted note needs.
const TIP_HEIGHT: u32 = PRE_FUNDING_TIP_HEIGHT + 20;
/// Within the last 100 blocks at [`TIP_HEIGHT`], and below the shielded note.
const LATE_BIRTHDAY_HEIGHT: u32 = TIP_HEIGHT - 30;
/// The fewest new blocks that leave one unscanned at the three-confirmation anchor.
const TIP_ADVANCE_BLOCKS: u32 = 3;
const FUNDING_ZAT: u64 = 1_000_000;
const PAYMENT_ZAT: u64 = 100_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_utxo_below_the_birthday_keeps_the_note_spendable_and_sync_reaches_the_tip()
-> Result<(), FixtureError> {
    let base = funded_wallet_at_the_tip().await?;
    let spendable = base
        .wallet
        .spendable_for_next_dispense(base.account_id)
        .await?;
    assert!(spendable.as_u64() > PAYMENT_ZAT, "the note is spendable");
    let history = list_history(&base).await?;
    assert_eq!(
        history.fully_scanned_height,
        Some(BlockHeight::from(TIP_HEIGHT))
    );
    let shielding_tx_id = history
        .entries
        .first()
        .map(|entry| entry.tx_id)
        .ok_or(FixtureError::Fixture("the shielding is in the history"))?;

    serve_transparent_utxo_worth(&base, EARLY_UTXO_TX_ID, EARLY_UTXO_HEIGHT, FUNDING_ZAT).await?;
    base.wallet
        .refresh_transparent_utxos(base.chain.as_ref())
        .await?;

    assert_eq!(
        base.wallet.status_snapshot().await?.scanned_height,
        Some(BlockHeight::from(EARLY_UTXO_HEIGHT - 1))
    );
    let lagging = list_history(&base).await?;
    assert_eq!(
        lagging.listed_through_height, None,
        "nothing is scanned from the new birthday yet"
    );
    assert!(lagging.entries.is_empty(), "{:?}", lagging.entries);
    assert_note_is_spendable(&base, spendable.as_u64()).await?;

    let first_sync = base.wallet.sync(base.chain.as_ref()).await?;
    assert!(first_sync.block_count > 0, "{first_sync:?}");
    assert_note_is_spendable(&base, spendable.as_u64()).await?;
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;

    let caught_up = list_history(&base).await?;
    assert_eq!(
        caught_up.fully_scanned_height,
        Some(BlockHeight::from(TIP_HEIGHT))
    );
    let listed: Vec<TxId> = caught_up.entries.iter().map(|entry| entry.tx_id).collect();
    assert!(listed.contains(&shielding_tx_id), "{listed:?}");
    assert!(
        listed.contains(&TxId::from_bytes(EARLY_UTXO_TX_ID)),
        "{listed:?}"
    );
    assert_note_is_spendable(&base, spendable.as_u64()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_utxo_below_a_birthday_near_the_tip_holds_the_note_until_the_next_sync()
-> Result<(), FixtureError> {
    let original = funded_wallet_at_the_tip().await?;
    let base = restored_chain_wallet(
        original.seed,
        LATE_BIRTHDAY_HEIGHT,
        TransparentGapLimit::DEFAULT,
        original.chain,
    )
    .await?;
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    let spendable = base
        .wallet
        .spendable_for_next_dispense(base.account_id)
        .await?;
    assert_note_is_spendable(&base, spendable.as_u64()).await?;

    serve_transparent_utxo_worth(&base, EARLY_UTXO_TX_ID, EARLY_UTXO_HEIGHT, FUNDING_ZAT).await?;
    base.wallet
        .refresh_transparent_utxos(base.chain.as_ref())
        .await?;
    let refusal = refusal_with_nothing_spendable(&base).await?;
    assert!(
        matches!(refusal, WalletError::InsufficientBalance { .. }),
        "{refusal:?}"
    );

    base.wallet.sync(base.chain.as_ref()).await?;
    assert_eq!(
        base.wallet.status_snapshot().await?.scanned_height,
        Some(BlockHeight::from(EARLY_UTXO_HEIGHT - 1)),
        "the older blocks still wait for a scan"
    );
    assert_note_is_spendable(&base, spendable.as_u64()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocks_that_arrive_during_the_rescan_hold_the_note_until_they_are_scanned()
-> Result<(), FixtureError> {
    let base = funded_wallet_at_the_tip().await?;
    let spendable = base
        .wallet
        .spendable_for_next_dispense(base.account_id)
        .await?;
    interrupt_sync_of_new_blocks(&base, TIP_HEIGHT).await?;
    assert_note_is_spendable(&base, spendable.as_u64()).await?;
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;

    serve_transparent_utxo_worth(&base, EARLY_UTXO_TX_ID, EARLY_UTXO_HEIGHT, FUNDING_ZAT).await?;
    base.wallet
        .refresh_transparent_utxos(base.chain.as_ref())
        .await?;
    assert_note_is_spendable(&base, spendable.as_u64()).await?;
    interrupt_sync_of_new_blocks(&base, TIP_HEIGHT + TIP_ADVANCE_BLOCKS).await?;
    let refusal = refusal_with_nothing_spendable(&base).await?;
    assert!(
        matches!(
            refusal,
            WalletError::ProposalRejected {
                kind: ProposalRejectionKind::Other,
                ..
            }
        ),
        "{refusal:?}"
    );

    base.wallet.sync(base.chain.as_ref()).await?;
    assert_eq!(
        base.wallet.status_snapshot().await?.scanned_height,
        Some(BlockHeight::from(EARLY_UTXO_HEIGHT - 1)),
        "the older blocks still wait for a scan"
    );
    assert_note_is_spendable(&base, spendable.as_u64()).await
}

/// Adds [`TIP_ADVANCE_BLOCKS`] above `tip_height` and fails the sync before it scans them.
async fn interrupt_sync_of_new_blocks(
    base: &ChainWallet,
    tip_height: u32,
) -> Result<(), FixtureError> {
    let scan_parent = BlockHeight::from(tip_height);
    base.chain_handle
        .advance_tip(BlockHeight::from(tip_height + TIP_ADVANCE_BLOCKS));
    base.chain_handle
        .fail_tree_state_at_next(scan_parent, 1, || ChainSourceError::BlockHeightBelowFloor {
            requested_height: scan_parent,
            earliest_height: BlockHeight::from(tip_height + 1),
        });
    let interrupted = base.wallet.sync(base.chain.as_ref()).await;
    assert!(
        matches!(
            interrupted,
            Err(WalletError::ChainSource(
                ChainSourceError::BlockHeightBelowFloor { .. }
            ))
        ),
        "{interrupted:?}"
    );
    Ok(())
}

/// A wallet born at [`BIRTHDAY_HEIGHT`] and synced to [`TIP_HEIGHT`] that owns one Sapling note.
async fn funded_wallet_at_the_tip() -> Result<ChainWallet, FixtureError> {
    let fresh = chain_wallet_from_birthday(
        regtest_with_nu7_from_height_one(),
        BIRTHDAY_HEIGHT,
        PRE_FUNDING_TIP_HEIGHT - 100,
        WalletOptions::default(),
        TransparentGapLimit::DEFAULT,
    )
    .await?;
    let base = fund_chain_wallet(fresh, PRE_FUNDING_TIP_HEIGHT, BIRTHDAY_HEIGHT, FUNDING_ZAT)
        .await?
        .base;
    base.chain_handle.advance_tip(BlockHeight::from(TIP_HEIGHT));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    Ok(base)
}

async fn list_history(base: &ChainWallet) -> Result<TransactionHistoryPage, FixtureError> {
    Ok(base
        .wallet
        .list_transaction_history(base.account_id, TransactionHistoryRequest::first_page(100))
        .await?)
}

/// The spendable balance is `expected_zat`, and a payment can select the note behind it.
async fn assert_note_is_spendable(
    base: &ChainWallet,
    expected_zat: u64,
) -> Result<(), FixtureError> {
    let spendable = base
        .wallet
        .spendable_for_next_dispense(base.account_id)
        .await?;
    assert_eq!(spendable.as_u64(), expected_zat);
    base.wallet.propose(payment(base)?).await?;
    Ok(())
}

/// The spendable balance is zero, and a payment is refused with the returned error.
async fn refusal_with_nothing_spendable(base: &ChainWallet) -> Result<WalletError, FixtureError> {
    let spendable = base
        .wallet
        .spendable_for_next_dispense(base.account_id)
        .await?;
    assert_eq!(spendable.as_u64(), 0);
    base.wallet
        .propose(payment(base)?)
        .await
        .err()
        .ok_or(FixtureError::Fixture("the payment was not refused"))
}

fn payment(base: &ChainWallet) -> Result<ProposalPlan, FixtureError> {
    let recipient = PaymentRecipient::SaplingAddress {
        encoded: foreign_sapling_address(base.network)
            .ok_or(FixtureError::Fixture("foreign address"))?,
        network: base.network,
    };
    Ok(ProposalPlan::conventional(
        base.account_id,
        recipient,
        PAYMENT_ZAT
            .try_into()
            .map_err(|_| FixtureError::Fixture("payment amount"))?,
        None,
    ))
}
