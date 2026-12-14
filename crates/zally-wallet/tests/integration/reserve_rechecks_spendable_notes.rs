//! A dispense hold is checked against the notes still spendable when storage records it.
//!
//! `Wallet::reserve_for_dispense` reads the spendable notes, then records the hold in a later
//! storage step. Each test takes that read, changes the wallet state the way a concurrent call
//! would, and then records the hold from the read, so the interleaving is fixed.

use zally_core::{BlockHeight, HoldId, IdempotencyKey, Zatoshis};
use zally_storage::{HeldNote, HoldRecord, StorageError, WalletStorage};
use zally_wallet::{ReserveForDispensePlan, WalletError};

use super::reorg_fixtures::{
    ChainWallet, FixtureError, FundedChain, TEX_RECIPIENT_HASH, funded_chain, pay_tex, sync_to_tip,
};

/// Blocks above the funded tip that give the shielded note its confirmations.
const CONFIRMATION_BLOCKS: u32 = 20;
const HOLD_ZAT: u64 = 10_000;
const SEND_KEY: &str = "send-after-the-read";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hold_read_before_a_send_spent_its_note_is_refused() -> Result<(), FixtureError> {
    let funded = spendable_funded_chain().await?;
    let base = &funded.base;
    let read = read_hold_as_reserve_does(base, "send-race").await?;

    pay_tex(
        base,
        SEND_KEY,
        TEX_RECIPIENT_HASH,
        funded.submitter.as_ref(),
    )
    .await?;

    let outcome = base
        .storage
        .create_hold_within_spendable_notes(read.clone())
        .await;
    assert!(
        matches!(
            outcome,
            Err(StorageError::InsufficientFunds { available_zat, .. })
                if available_zat == Zatoshis::zero()
        ),
        "the send spent the only note the read counted: {outcome:?}"
    );
    assert_eq!(active_hold_count(base).await?, 0);
    let reserved = base.wallet.reserve_for_dispense(plan_for(&read)).await;
    assert!(
        matches!(reserved, Err(WalletError::InsufficientBalance { .. })),
        "the wallet refuses the reservation once the note is spent: {reserved:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hold_read_before_the_tip_fell_below_its_note_is_refused() -> Result<(), FixtureError> {
    let funded = spendable_funded_chain().await?;
    let base = &funded.base;
    let read = read_hold_as_reserve_does(base, "tip-race").await?;
    let read_tip_height = base
        .storage
        .find_visible_tip()
        .await?
        .ok_or(FixtureError::Fixture("the synced wallet records a tip"))?;

    let earlier_tip_height = BlockHeight::from(funded.funding_height - 1);
    base.storage
        .record_chain_tips(earlier_tip_height, earlier_tip_height)
        .await?;
    let outcome = base
        .storage
        .create_hold_within_spendable_notes(read.clone())
        .await;
    assert!(
        matches!(
            outcome,
            Err(StorageError::InsufficientFunds { available_zat, .. })
                if available_zat == Zatoshis::zero()
        ),
        "no note is spendable in the block after the new tip: {outcome:?}"
    );
    assert_eq!(active_hold_count(base).await?, 0);

    base.storage
        .record_chain_tips(read_tip_height, read_tip_height)
        .await?;
    base.storage
        .create_hold_within_spendable_notes(read)
        .await?;
    assert_eq!(active_hold_count(base).await?, 1);
    Ok(())
}

async fn spendable_funded_chain() -> Result<FundedChain, FixtureError> {
    let funded = funded_chain(200).await?;
    let base = &funded.base;
    base.chain_handle
        .advance_tip(BlockHeight::from(funded.tip_height + CONFIRMATION_BLOCKS));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    Ok(funded)
}

/// Reads what `Wallet::reserve_for_dispense` reads before it records a hold, and builds the
/// hold it would record from that read.
async fn read_hold_as_reserve_does(
    base: &ChainWallet,
    request: &'static str,
) -> Result<HoldRecord, FixtureError> {
    let next_block_height = base.storage.find_visible_tip().await?.map_or_else(
        || BlockHeight::from(0),
        |tip| BlockHeight::from(tip.as_u32() + 1),
    );
    let notes = base
        .storage
        .list_spendable_shielded_notes(base.account_id, next_block_height)
        .await?;
    let notes_zat = notes
        .iter()
        .map(|note| note.value_zat.as_u64())
        .sum::<u64>();
    if notes_zat < HOLD_ZAT {
        return Err(FixtureError::Fixture("the funded note covers the hold"));
    }
    let key = IdempotencyKey::try_from(request.to_owned())
        .map_err(|_| FixtureError::Fixture("request id"))?;
    Ok(HoldRecord {
        hold_id: HoldId::new(),
        request_id: key.clone(),
        idempotency_key: key,
        account_id: base.account_id,
        amount_zat: zatoshis(HOLD_ZAT)?,
        spendable_for_check_zat: zatoshis(notes_zat)?,
        locked_notes: notes
            .iter()
            .map(|note| HeldNote::new(note.protocol, note.value_zat, note.tx_id, note.output_index))
            .collect(),
        reserved_at_ms: 1_700_000_000_000,
    })
}

async fn active_hold_count(base: &ChainWallet) -> Result<usize, FixtureError> {
    Ok(base.storage.list_active_holds(base.account_id).await?.len())
}

fn plan_for(record: &HoldRecord) -> ReserveForDispensePlan {
    ReserveForDispensePlan::new(
        record.account_id,
        record.amount_zat,
        record.request_id.clone(),
        record.idempotency_key.clone(),
    )
}

fn zatoshis(zat: u64) -> Result<Zatoshis, FixtureError> {
    Zatoshis::try_from(zat).map_err(|_| FixtureError::Fixture("zatoshi value out of range"))
}
