//! `Wallet::list_transaction_history` pages an account's mined activity newest first.
//!
//! The wallet receives a transparent UTXO, shields it into Sapling, and pays a TEX address,
//! whose two ZIP 320 steps the mock mines in one block. The history reports each mined
//! transaction once with its balance change and fee, pages deterministically inside that
//! block, stays put while the tip advances, and refuses a cursor a reorg made stale.

use std::sync::Arc;

use zally_core::{AccountId, BlockHeight, TxId};
use zally_testkit::MockSubmitter;
use zally_wallet::{
    SyncDriverPhase, TransactionHistoryCursor, TransactionHistoryEntry, TransactionHistoryPage,
    TransactionHistoryRequest, Wallet, WalletError,
};
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;

use super::reorg_fixtures::{
    FixtureError, FundedChain, PRE_FUNDING_TIP_HEIGHT, SPEND_TIP_HEIGHT, TEX_RECIPIENT_HASH,
    TRANSPARENT_FUNDING_TX_ID, compact_transaction, fast_driver_options, funded_chain,
    parsed_transaction_id, pay_tex, record_transparent_utxo_at, sapling_trees_after, start_driver,
    sync_to_tip, wait_for_driver,
};

const TRANSPARENT_RECEIVE_ZAT: i64 = 1_000_000;
const TEX_PAYMENT_ZAT: u64 = 50_000;
const PAYMENT_KEY: &str = "tex-history-0001";
/// Blocks the tip runs past the block that mines the payment.
const BLOCKS_AFTER_PAYMENT: u32 = 15;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_reports_each_mined_receive_and_spend_with_its_amounts() -> Result<(), FixtureError>
{
    let paid = PaidWallet::new().await?;
    let page = paid
        .list(TransactionHistoryRequest::first_page(100))
        .await?;

    assert!(
        page.next_cursor.is_none(),
        "one page holds the whole history"
    );
    assert_eq!(page.fully_scanned_height, Some(paid.tip_height()));
    assert_eq!(page.listed_through_height, Some(paid.tip_height()));
    assert_eq!(page.settled_tip_height, Some(paid.tip_height()));
    let [first, second, shielding, receive] = page.entries.as_slice() else {
        return Err(FixtureError::Fixture("four mined transactions"));
    };

    assert_eq!(receive.tx_id, TxId::from_bytes(TRANSPARENT_FUNDING_TX_ID));
    assert_eq!(receive.mined_height, BlockHeight::from(1));
    assert_eq!(receive.delta_zat, TRANSPARENT_RECEIVE_ZAT);
    assert_eq!(
        receive.fee_zat, None,
        "the wallet does not know a received transaction's fee"
    );

    let funded = &paid.funded;
    assert_eq!(shielding.tx_id, funded.shielding_tx_id);
    assert_eq!(
        shielding.mined_height,
        BlockHeight::from(funded.funding_height)
    );
    assert_eq!(
        shielding.delta_zat,
        -known_fee_zat(shielding)?,
        "shielding moves the account's own funds and costs only its fee"
    );

    let payment_height = BlockHeight::from(paid.payment_height);
    assert_eq!(first.mined_height, payment_height);
    assert_eq!(second.mined_height, payment_height);
    assert!(
        first.tx_id.as_bytes() > second.tx_id.as_bytes(),
        "entries of one block order by transaction ID, descending"
    );
    let (funding_step, paying_step) = if first.tx_id == paid.funding_step_tx_id {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(funding_step.tx_id, paid.funding_step_tx_id);
    assert_eq!(paying_step.tx_id, paid.paying_step_tx_id);
    assert_eq!(
        funding_step.delta_zat,
        -known_fee_zat(funding_step)?,
        "the funding step pays the wallet's own ephemeral address and costs only its fee"
    );
    let ephemeral_zat = i64::try_from(paid.ephemeral_output_zat)
        .map_err(|_| FixtureError::Fixture("ephemeral output value"))?;
    assert_eq!(paying_step.delta_zat, -ephemeral_zat);
    assert_eq!(
        known_fee_zat(paying_step)?,
        ephemeral_zat - i64::try_from(TEX_PAYMENT_ZAT).unwrap_or(i64::MAX),
        "the paying step forwards the ephemeral output to the TEX recipient, less its fee"
    );

    let history_zat: i64 = page.entries.iter().map(|entry| entry.delta_zat).sum();
    assert_eq!(
        history_zat,
        paid.unspent_shielded_zat().await?,
        "the history nets to what the account still holds"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_pages_deterministically_inside_one_block() -> Result<(), FixtureError> {
    let paid = PaidWallet::new().await?;
    let whole = paid
        .list(TransactionHistoryRequest::first_page(100))
        .await?;

    for page_entry_count in [1, 2, 3] {
        let paged = paid.list_every_page(page_entry_count).await?;
        assert_eq!(
            paged, whole.entries,
            "pages of {page_entry_count} repeat and skip nothing"
        );
    }
    let again = paid
        .list(TransactionHistoryRequest::first_page(100))
        .await?;
    assert_eq!(again.entries, whole.entries, "the order is stable");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_advancing_tip_neither_repeats_nor_skips_entries() -> Result<(), FixtureError> {
    let paid = PaidWallet::new().await?;
    let whole = paid
        .list(TransactionHistoryRequest::first_page(100))
        .await?;
    let first = paid.list(TransactionHistoryRequest::first_page(2)).await?;
    let cursor = first
        .next_cursor
        .ok_or(FixtureError::Fixture("a second page follows"))?;

    let base = &paid.funded.base;
    let advanced_tip = paid.tip_height().as_u32() + 5;
    base.chain_handle
        .advance_tip(BlockHeight::from(advanced_tip));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    let later_receive = [0x99; 32];
    record_transparent_utxo_at(base, later_receive, advanced_tip - 1).await?;

    let second = paid
        .list(TransactionHistoryRequest::next_page(cursor, 100))
        .await?;
    assert_eq!(
        [first.entries.as_slice(), second.entries.as_slice()].concat(),
        whole.entries,
        "the listing stays pinned to the block its first page read"
    );
    assert_eq!(second.listed_through_height, Some(paid.tip_height()));
    assert_eq!(
        second.fully_scanned_height,
        Some(BlockHeight::from(advanced_tip))
    );
    assert!(second.next_cursor.is_none());

    let restarted = paid
        .list(TransactionHistoryRequest::first_page(100))
        .await?;
    let newest = restarted
        .entries
        .first()
        .ok_or(FixtureError::Fixture("a newest entry"))?;
    assert_eq!(newest.tx_id, TxId::from_bytes(later_receive));
    assert_eq!(newest.delta_zat, TRANSPARENT_RECEIVE_ZAT);
    assert_eq!(restarted.entries.get(1..), Some(whole.entries.as_slice()));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reorg_of_the_pinned_block_makes_its_cursor_stale() -> Result<(), FixtureError> {
    let paid = PaidWallet::new().await?;
    let base = &paid.funded.base;
    let handle = start_driver(&base.wallet, &base.chain, None, fast_driver_options())?;
    let mut seen = Vec::new();
    let tip_height = paid.tip_height();
    wait_for_driver(&handle, &mut seen, |snapshot| {
        snapshot.phase == SyncDriverPhase::Waiting && snapshot.scanned_height == Some(tip_height)
    })
    .await?;
    let first = paid.list(TransactionHistoryRequest::first_page(1)).await?;
    let cursor = first
        .next_cursor
        .ok_or(FixtureError::Fixture("a second page follows"))?;

    let fork_tip_height = BlockHeight::from(tip_height.as_u32() + 1);
    base.chain_handle
        .trigger_reorg(BlockHeight::from(tip_height.as_u32() - 1), fork_tip_height);
    wait_for_driver(&handle, &mut seen, |snapshot| {
        snapshot.phase == SyncDriverPhase::Waiting
            && snapshot.scanned_height == Some(fork_tip_height)
    })
    .await?;

    let stale = paid
        .list(TransactionHistoryRequest::next_page(cursor, 1))
        .await;
    assert!(
        matches!(
            &stale,
            Err(WalletError::TransactionHistoryCursorStale { anchor_height })
                if *anchor_height == tip_height
        ),
        "a cursor pinned to a replaced block is refused: {stale:?}"
    );
    let restarted = paid
        .list(TransactionHistoryRequest::first_page(100))
        .await?;
    assert_eq!(restarted.listed_through_height, Some(fork_tip_height));
    assert_eq!(
        restarted.entries.len(),
        4,
        "a reorg above the activity keeps it"
    );
    handle.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_refuses_an_unknown_account_and_a_foreign_cursor() -> Result<(), FixtureError> {
    let paid = PaidWallet::new().await?;
    let other = funded_chain(PRE_FUNDING_TIP_HEIGHT).await?;
    sync_to_tip(&other.base.wallet, other.base.chain.as_ref()).await?;

    let unknown = paid
        .funded
        .base
        .wallet
        .list_transaction_history(
            other.base.account_id,
            TransactionHistoryRequest::first_page(10),
        )
        .await;
    assert!(
        matches!(unknown, Err(WalletError::AccountNotFound)),
        "an account the wallet does not hold is refused: {unknown:?}"
    );

    let cursor = paid
        .list(TransactionHistoryRequest::first_page(1))
        .await?
        .next_cursor
        .ok_or(FixtureError::Fixture("a second page follows"))?;
    let decoded =
        TransactionHistoryCursor::from_bytes(paid.wallet().network(), &cursor.to_bytes())?;
    let foreign = other
        .base
        .wallet
        .list_transaction_history(
            other.base.account_id,
            TransactionHistoryRequest::next_page(decoded, 10),
        )
        .await;
    assert!(
        matches!(
            foreign,
            Err(WalletError::TransactionHistoryCursorScopeMismatch)
        ),
        "another account's cursor is refused: {foreign:?}"
    );
    Ok(())
}

/// A funded wallet whose TEX payment the mock mined in one block, synced past it.
struct PaidWallet {
    funded: FundedChain,
    payment_height: u32,
    funding_step_tx_id: TxId,
    paying_step_tx_id: TxId,
    /// Value the funding step sent to the wallet's ephemeral address.
    ephemeral_output_zat: u64,
}

impl PaidWallet {
    async fn new() -> Result<Self, FixtureError> {
        let funded = funded_chain(PRE_FUNDING_TIP_HEIGHT).await?;
        let base = &funded.base;
        base.chain_handle
            .advance_tip(BlockHeight::from(SPEND_TIP_HEIGHT));
        sync_to_tip(&base.wallet, base.chain.as_ref()).await?;

        let submitter = Arc::new(
            MockSubmitter::accepting(base.network).with_tx_id_derivation(parsed_transaction_id),
        );
        pay_tex(base, PAYMENT_KEY, TEX_RECIPIENT_HASH, submitter.as_ref()).await?;
        let sent_steps = submitter.handle().submitted_bytes();
        let [funding_bytes, paying_bytes] = sent_steps.as_slice() else {
            return Err(FixtureError::Fixture("a TEX payment submits two steps"));
        };
        let funding_step = Transaction::read(funding_bytes.as_slice(), BranchId::Nu7)?;
        let paying_step = Transaction::read(paying_bytes.as_slice(), BranchId::Nu7)?;
        let ephemeral_output_zat = funding_step
            .transparent_bundle()
            .and_then(|bundle| bundle.vout().first())
            .map(|output| output.value().into_u64())
            .ok_or(FixtureError::Fixture(
                "the funding step pays an ephemeral address",
            ))?;

        let payment_height = SPEND_TIP_HEIGHT + 1;
        base.chain_handle.mine_transactions(
            BlockHeight::from(payment_height),
            vec![
                compact_transaction(&funding_step, 1)?,
                compact_transaction(&paying_step, 2)?,
            ],
            sapling_trees_after(&[&funded.shielding, &funding_step])?,
        );
        base.chain_handle
            .advance_tip(BlockHeight::from(payment_height + BLOCKS_AFTER_PAYMENT));
        sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
        Ok(Self {
            payment_height,
            funding_step_tx_id: TxId::from_bytes(*funding_step.txid().as_ref()),
            paying_step_tx_id: TxId::from_bytes(*paying_step.txid().as_ref()),
            ephemeral_output_zat,
            funded,
        })
    }

    fn tip_height(&self) -> BlockHeight {
        BlockHeight::from(self.payment_height + BLOCKS_AFTER_PAYMENT)
    }

    fn wallet(&self) -> &Wallet {
        &self.funded.base.wallet
    }

    const fn account_id(&self) -> AccountId {
        self.funded.base.account_id
    }

    async fn list(
        &self,
        request: TransactionHistoryRequest,
    ) -> Result<TransactionHistoryPage, WalletError> {
        self.wallet()
            .list_transaction_history(self.account_id(), request)
            .await
    }

    /// Reads every page of `page_entry_count` entries and checks each page's bound.
    async fn list_every_page(
        &self,
        page_entry_count: u32,
    ) -> Result<Vec<TransactionHistoryEntry>, FixtureError> {
        let mut entries = Vec::new();
        let mut request = TransactionHistoryRequest::first_page(page_entry_count);
        loop {
            let page = self.list(request).await?;
            let bound = usize::try_from(page_entry_count).unwrap_or(usize::MAX);
            assert!(
                page.entries.len() <= bound,
                "a page holds at most its bound"
            );
            entries.extend(page.entries);
            match page.next_cursor {
                Some(cursor) => {
                    request = TransactionHistoryRequest::next_page(cursor, page_entry_count);
                }
                None => return Ok(entries),
            }
        }
    }

    async fn unspent_shielded_zat(&self) -> Result<i64, FixtureError> {
        let notes = self
            .wallet()
            .list_unspent_shielded_notes(self.account_id())
            .await?;
        let total_zat: u64 = notes.iter().map(|note| note.value.as_u64()).sum();
        i64::try_from(total_zat).map_err(|_| FixtureError::Fixture("shielded total"))
    }
}

/// The entry's fee, which the wallet knows for a transaction it created.
fn known_fee_zat(entry: &TransactionHistoryEntry) -> Result<i64, FixtureError> {
    let fee_zat = entry
        .fee_zat
        .ok_or(FixtureError::Fixture("the wallet knows its own fee"))?;
    let fee_zat =
        i64::try_from(fee_zat.as_u64()).map_err(|_| FixtureError::Fixture("fee value"))?;
    assert!(fee_zat > 0, "a mined transaction pays a fee");
    Ok(fee_zat)
}
