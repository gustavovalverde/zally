//! A ZIP 320 TEX payment that both steps mine in one block keeps its idempotency key after a
//! birthday rebuild.
//!
//! The paying step spends an output of the funding step. A rescan from the birthday recognizes
//! that spend only if it already knows the output, which it learns from the same block, so
//! without help it reads the mined payment as never mined, judges it unmineable once it
//! expires, frees its key, and a retry pays again. The rebuilt wallet knows every ephemeral
//! address the prior wallet used and stores the carried steps before the rescan, so its own
//! scan recognizes the payment. The chain source is only a second guard: a source that reports
//! a mined payment missing cannot free its key.

use futures_util::FutureExt as _;
use zally_core::{
    BlockHeight, CompactTransaction, CompactTransparentOutput, IdempotencyKey, TransparentGapLimit,
    TxId, Zatoshis,
};
use zally_storage::{StorageError, WalletStorage as _};
use zally_testkit::{MockSubmitter, MockTransactionStatusMode};
use zally_wallet::{RetryPolicy, WalletError, WalletEvent, WalletEventStream};
use zcash_keys::keys::transparent::NonHardenedChildIndex;
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;
use zcash_transparent::address::Script;

use super::reorg_fixtures::{
    FixtureError, FundedChain, PRE_FUNDING_TIP_HEIGHT, SPEND_TIP_HEIGHT, TEX_RECIPIENT_HASH,
    compact_transaction, funded_chain_with_gap_limit, pay_tex, sapling_trees_after, sync_to_tip,
};

const PAYMENT_KEY: &str = "tex-payout-0001";
/// Blocks a test advances past each block it mines before the wallet builds again. The wallet
/// reserves ephemeral addresses past a used one only once that use is settled.
const BLOCKS_AFTER_EACH_MINED_BLOCK: u32 = zcash_keys::keys::transparent::window::SETTLEMENT_DEPTH;
/// Blocks past a payment that make its change spendable but leave the payment unsettled.
const BLOCKS_TO_SPEND_CHANGE: u32 = 20;
/// Blocks past the payment's mined height where the verdict judges it, beyond its expiry.
const BLOCKS_PAST_EXPIRY: u32 = 200;
/// An ephemeral gap of one: the rebuilt account knows only the first ephemeral address until
/// its rescan meets a use of it.
const EPHEMERAL_GAP_OF_ONE: TransparentGapLimit = TransparentGapLimit {
    external: 20,
    internal: 10,
    ephemeral: 1,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tex_payment_mined_in_one_block_keeps_its_key_after_a_rebuild() -> Result<(), FixtureError>
{
    let paid = TexWallet::new(TransparentGapLimit::DEFAULT)
        .await?
        .pay_then_rebuild()
        .await?;
    paid.mine_both_steps(PayingStepForm::Complete)?;
    let events = published_events(paid.settle_past_expiry().await?)?;

    paid.assert_paid_once(&events).await?;
    paid.assert_recognized_by_the_scan(&events);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mined_payment_the_scan_cannot_recognize_keeps_its_key() -> Result<(), FixtureError> {
    let paid = TexWallet::new(TransparentGapLimit::DEFAULT)
        .await?
        .pay_then_rebuild()
        .await?;
    paid.mine_both_steps(PayingStepForm::WithoutTransparentInputs)?;
    let events = published_events(paid.settle_past_expiry().await?)?;

    assert!(
        !events.iter().any(|event| matches!(
            event,
            WalletEvent::TransactionConfirmed { tx_id, .. } if *tx_id == paid.paying_tx_id
        )),
        "a compact block without the paying step's inputs leaves the scan blind to it"
    );
    paid.assert_paid_once(&events).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_past_the_rebuilt_ephemeral_gap_keeps_its_key_when_the_source_reports_it_missing()
-> Result<(), FixtureError> {
    let mut wallet = TexWallet::new(EPHEMERAL_GAP_OF_ONE).await?;
    wallet
        .pay_and_mine("tex-payout-earlier", [0x40; 20])
        .await?;
    let paid = wallet.pay_then_rebuild().await?;
    paid.assert_funding_step_pays_ephemeral_index(1)?;
    paid.mine_both_steps(PayingStepForm::Complete)?;
    paid.report_every_transaction_missing();
    let events = published_events(paid.settle_past_expiry().await?)?;

    paid.assert_paid_once(&events).await?;
    paid.assert_recognized_by_the_scan(&events);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_far_past_the_default_ephemeral_gap_keeps_its_key_when_the_source_reports_it_missing()
-> Result<(), FixtureError> {
    let gap = TransparentGapLimit::DEFAULT.ephemeral;
    let mut wallet = TexWallet::new(TransparentGapLimit::DEFAULT).await?;
    for last_index_of_gap in [gap - 1, 2 * gap - 1, 3 * gap - 1] {
        wallet.receive_at_ephemeral_index(last_index_of_gap).await?;
    }
    let paid = wallet.pay_then_rebuild().await?;
    paid.assert_funding_step_pays_ephemeral_index(3 * gap)?;
    paid.mine_both_steps(PayingStepForm::Complete)?;
    paid.report_every_transaction_missing();
    let events = published_events(paid.settle_past_expiry().await?)?;

    paid.assert_paid_once(&events).await?;
    paid.assert_recognized_by_the_scan(&events);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_recognized_after_a_rebuild_is_recognized_after_another()
-> Result<(), FixtureError> {
    let paid = TexWallet::new(TransparentGapLimit::DEFAULT)
        .await?
        .pay_then_rebuild()
        .await?;
    paid.mine_both_steps(PayingStepForm::Complete)?;
    let first = published_events(paid.settle_past_expiry().await?)?;
    paid.assert_recognized_by_the_scan(&first);
    let base = &paid.wallet.funded.base;
    // A sync driver's reconciliation drops each step from the reverted-broadcast ledger once
    // the scan sees it mined; the wallet database then holds the only copy of their bytes.
    for step in [&paid.funding_step, &paid.paying_step] {
        base.storage
            .clear_reverted_broadcast(TxId::from_bytes(*step.txid().as_ref()))
            .await?;
    }

    base.wallet.reset_to_birthday(base.chain.as_ref()).await?;
    paid.report_every_transaction_missing();
    let second = published_events(paid.settle_past_expiry().await?)?;

    paid.assert_paid_once(&second).await?;
    paid.assert_recognized_by_the_scan(&second);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_the_scan_passed_without_its_funding_output_is_never_judged_unmineable()
-> Result<(), FixtureError> {
    let paid = TexWallet::new(TransparentGapLimit::DEFAULT)
        .await?
        .pay_then_rebuild()
        .await?;
    let base = &paid.wallet.funded.base;
    // The rebuilt ledger loses the funding step's bytes, so the rescan cannot know its output
    // before it meets the block that mines both steps.
    base.storage
        .clear_reverted_broadcast(TxId::from_bytes(*paid.funding_step.txid().as_ref()))
        .await?;
    paid.mine_both_steps(PayingStepForm::Complete)?;
    paid.report_every_transaction_missing();
    let events = paid.settle_past_expiry().await?;
    // By now the scan has recorded the funding output; a later verdict must still wait.
    base.wallet.sync(base.chain.as_ref()).await?;
    let events = published_events(events)?;

    assert!(
        events.iter().any(|event| matches!(
            event,
            WalletEvent::PendingBroadcastVerdictWithheld { tx_id, .. }
                if *tx_id == paid.paying_tx_id
        )),
        "the wallet reports that it holds the verdict"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WalletEvent::PendingBroadcastUnmineable { .. })),
        "a payment the scan may have missed is never judged unmineable"
    );
    assert_eq!(
        base.storage
            .find_idempotent_submission(&idempotency_key(PAYMENT_KEY)?)
            .await?,
        Some(paid.paying_tx_id),
        "the key stays bound to the payment"
    );
    let retry_submitter =
        MockSubmitter::accepting(base.network).with_tx_id_derivation(nu7_transaction_id);
    let retried = pay_tex(
        &paid.wallet.funded.base,
        PAYMENT_KEY,
        TEX_RECIPIENT_HASH,
        &retry_submitter,
    )
    .await;
    assert!(
        matches!(
            retried,
            Err(WalletError::PendingBroadcastUnsettled { tx_id, .. }) if tx_id == paid.paying_tx_id
        ),
        "a retry waits for the verdict: {retried:?}"
    );
    assert!(
        retry_submitter.handle().submitted_bytes().is_empty(),
        "a retry pays nothing again"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tex_payment_past_the_ephemeral_gap_reports_the_gap_limit() -> Result<(), FixtureError> {
    let mut wallet = TexWallet::new(EPHEMERAL_GAP_OF_ONE).await?;
    let (funding_step, paying_step) = wallet.pay(PAYMENT_KEY, TEX_RECIPIENT_HASH).await?;
    let block = vec![
        compact_transaction(&funding_step, 1)?,
        compact_transaction(&paying_step, 2)?,
    ];
    wallet.sapling_history.push(funding_step);
    wallet
        .mine_next_block_and_sync(block, BLOCKS_TO_SPEND_CHANGE)
        .await?;
    let base = &wallet.funded.base;
    let submitter =
        MockSubmitter::accepting(base.network).with_tx_id_derivation(nu7_transaction_id);

    let refused = pay_tex(base, "tex-payout-0002", [0x40; 20], &submitter).await;
    assert!(
        matches!(
            refused,
            Err(WalletError::Storage(
                StorageError::TransparentGapLimitReached {
                    scope: "ephemeral",
                    next_index: 1,
                }
            ))
        ),
        "{refused:?}"
    );
    assert_eq!(submitter.handle().submission_count(), 0);
    Ok(())
}

/// How the mock serves the paying step to the wallet's scan.
#[derive(Clone, Copy)]
enum PayingStepForm {
    /// With its transparent inputs, as a source serves it.
    Complete,
    /// Without its transparent inputs, so no scan can match its spend.
    WithoutTransparentInputs,
}

/// A funded wallet synced to [`SPEND_TIP_HEIGHT`] that pays TEX addresses.
struct TexWallet {
    funded: FundedChain,
    /// Mined transactions with Sapling outputs, in chain order, for the mock's trees.
    sapling_history: Vec<Transaction>,
    tip_height: u32,
}

impl TexWallet {
    async fn new(gap_limit: TransparentGapLimit) -> Result<Self, FixtureError> {
        let funded = funded_chain_with_gap_limit(PRE_FUNDING_TIP_HEIGHT, gap_limit).await?;
        let base = &funded.base;
        base.chain_handle
            .advance_tip(BlockHeight::from(SPEND_TIP_HEIGHT));
        sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
        base.wallet.set_retry_policy(RetryPolicy::none());
        let sapling_history = vec![funded.shielding.clone()];
        Ok(Self {
            funded,
            sapling_history,
            tip_height: SPEND_TIP_HEIGHT,
        })
    }

    /// Pays a TEX address under `key`, mines both steps in the next block, and syncs past it,
    /// so the payment uses up an ephemeral address.
    async fn pay_and_mine(
        &mut self,
        key: &str,
        recipient_hash: [u8; 20],
    ) -> Result<(), FixtureError> {
        let (funding_step, paying_step) = self.pay(key, recipient_hash).await?;
        let block = vec![
            compact_transaction(&funding_step, 1)?,
            compact_transaction(&paying_step, 2)?,
        ];
        self.sapling_history.push(funding_step);
        self.mine_next_block_and_sync(block, BLOCKS_AFTER_EACH_MINED_BLOCK)
            .await
    }

    /// Mines a payment from outside the wallet to its ephemeral address at `index`, which
    /// moves the start of its ephemeral gap past `index`.
    async fn receive_at_ephemeral_index(&mut self, index: u32) -> Result<(), FixtureError> {
        let index_byte = u8::try_from(index).map_err(|_| FixtureError::Fixture("index"))?;
        let receipt = CompactTransaction {
            index: 1,
            tx_id: TxId::from_bytes([index_byte; 32]),
            fee_zat: None,
            sapling_spends: Vec::new(),
            sapling_outputs: Vec::new(),
            orchard_actions: Vec::new(),
            ironwood_actions: Vec::new(),
            transparent_inputs: Vec::new(),
            transparent_outputs: vec![CompactTransparentOutput {
                value_zat: Zatoshis::try_from(10_000_u64)
                    .map_err(|_| FixtureError::Fixture("receipt value"))?,
                script_pub_key_bytes: ephemeral_script(&self.funded, index)?,
            }],
        };
        self.mine_next_block_and_sync(vec![receipt], BLOCKS_AFTER_EACH_MINED_BLOCK)
            .await
    }

    async fn mine_next_block_and_sync(
        &mut self,
        block: Vec<CompactTransaction>,
        blocks_after: u32,
    ) -> Result<(), FixtureError> {
        let base = &self.funded.base;
        let mined_height = self.tip_height + 1;
        base.chain_handle.mine_transactions(
            BlockHeight::from(mined_height),
            block,
            sapling_trees_after(&self.sapling_history.iter().collect::<Vec<_>>())?,
        );
        self.tip_height = mined_height + blocks_after;
        base.chain_handle
            .advance_tip(BlockHeight::from(self.tip_height));
        sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
        Ok(())
    }

    /// Pays a TEX address under `key` and returns its funding and paying steps.
    async fn pay(
        &self,
        key: &str,
        recipient_hash: [u8; 20],
    ) -> Result<(Transaction, Transaction), FixtureError> {
        let submitter = MockSubmitter::accepting(self.funded.base.network)
            .with_tx_id_derivation(nu7_transaction_id);
        let paid = pay_tex(&self.funded.base, key, recipient_hash, &submitter).await?;
        let sent_steps = submitter.handle().submitted_bytes();
        let [funding_bytes, paying_bytes] = sent_steps.as_slice() else {
            return Err(FixtureError::Fixture("a TEX payment submits two steps"));
        };
        let funding_step = Transaction::read(funding_bytes.as_slice(), BranchId::Nu7)?;
        let paying_step = Transaction::read(paying_bytes.as_slice(), BranchId::Nu7)?;
        if paid.tx_id() != TxId::from_bytes(*paying_step.txid().as_ref()) {
            return Err(FixtureError::Fixture("the send returns its paying step"));
        }
        Ok((funding_step, paying_step))
    }

    /// Pays a TEX address under [`PAYMENT_KEY`], then rebuilds the wallet from its birthday.
    async fn pay_then_rebuild(self) -> Result<PaidThenRebuilt, FixtureError> {
        let (funding_step, paying_step) = self.pay(PAYMENT_KEY, TEX_RECIPIENT_HASH).await?;
        let base = &self.funded.base;
        base.wallet.reset_to_birthday(base.chain.as_ref()).await?;
        Ok(PaidThenRebuilt {
            paying_tx_id: TxId::from_bytes(*paying_step.txid().as_ref()),
            mined_height: self.tip_height + 1,
            funding_step,
            paying_step,
            wallet: self,
        })
    }
}

/// A wallet that paid a TEX address in two accepted steps, then rebuilt from its birthday.
struct PaidThenRebuilt {
    wallet: TexWallet,
    funding_step: Transaction,
    paying_step: Transaction,
    paying_tx_id: TxId,
    mined_height: u32,
}

impl PaidThenRebuilt {
    fn mine_both_steps(&self, paying_form: PayingStepForm) -> Result<(), FixtureError> {
        let mut paying = compact_transaction(&self.paying_step, 2)?;
        if matches!(paying_form, PayingStepForm::WithoutTransparentInputs) {
            paying.transparent_inputs.clear();
        }
        let mut sapling_history = self.wallet.sapling_history.iter().collect::<Vec<_>>();
        sapling_history.push(&self.funding_step);
        self.wallet.funded.base.chain_handle.mine_transactions(
            BlockHeight::from(self.mined_height),
            vec![compact_transaction(&self.funding_step, 1)?, paying],
            sapling_trees_after(&sapling_history)?,
        );
        Ok(())
    }

    /// Makes the chain source answer every transaction lookup with `NotFound`, so the wallet's
    /// own scan is the only evidence that the payment mined.
    fn report_every_transaction_missing(&self) {
        self.wallet
            .funded
            .base
            .chain_handle
            .set_transaction_status_mode(MockTransactionStatusMode::AlwaysNotFound);
    }

    /// Rescans past the payment's expiry with the settled tip there, so the verdict runs.
    async fn settle_past_expiry(&self) -> Result<WalletEventStream, FixtureError> {
        let base = &self.wallet.funded.base;
        let events = base.wallet.observe();
        base.chain_handle
            .advance_tip(BlockHeight::from(self.mined_height + BLOCKS_PAST_EXPIRY));
        sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
        base.wallet.sync(base.chain.as_ref()).await?;
        Ok(events)
    }

    fn assert_recognized_by_the_scan(&self, events: &[WalletEvent]) {
        assert!(
            events.iter().any(|event| matches!(
                event,
                WalletEvent::TransactionConfirmed { tx_id, confirmed_at_height }
                    if *tx_id == self.paying_tx_id
                        && *confirmed_at_height == BlockHeight::from(self.mined_height)
            )),
            "the rescan recognizes the paying step mined in the block that funds it"
        );
    }

    /// Checks the test's premise: the funding step pays the ephemeral address at `index`.
    fn assert_funding_step_pays_ephemeral_index(&self, index: u32) -> Result<(), FixtureError> {
        let script = ephemeral_script(&self.wallet.funded, index)?;
        let is_paid = self
            .funding_step
            .transparent_bundle()
            .is_some_and(|bundle| {
                bundle
                    .vout()
                    .iter()
                    .any(|output| output.script_pubkey().0.0 == script)
            });
        assert!(is_paid, "the funding step pays ephemeral address {index}");
        Ok(())
    }

    async fn assert_paid_once(&self, events: &[WalletEvent]) -> Result<(), FixtureError> {
        let funded = &self.wallet.funded;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, WalletEvent::PendingBroadcastUnmineable { .. })),
            "a mined payment is never judged unmineable"
        );
        assert_eq!(
            funded
                .base
                .storage
                .find_idempotent_submission(&idempotency_key(PAYMENT_KEY)?)
                .await?,
            Some(self.paying_tx_id),
            "the key stays bound to the mined payment"
        );
        let retry_submitter =
            MockSubmitter::accepting(funded.base.network).with_tx_id_derivation(nu7_transaction_id);
        let retried = pay_tex(
            &funded.base,
            PAYMENT_KEY,
            TEX_RECIPIENT_HASH,
            &retry_submitter,
        )
        .await?;
        assert_eq!(
            retried.tx_id(),
            self.paying_tx_id,
            "a retry answers with the mined payment"
        );
        assert_eq!(
            retried.signed.fee_zat.as_u64(),
            super::reorg_fixtures::paid_fee_zat(&self.paying_step, |outpoint| {
                super::reorg_fixtures::spent_output_zat(&self.funding_step, outpoint)
            })?,
            "the rebuilt wallet reports the fee of the mined paying step"
        );
        assert!(
            retry_submitter.handle().submitted_bytes().is_empty(),
            "a retry pays nothing again"
        );
        Ok(())
    }
}

/// Manual sync publishes before it returns. Drain only the events already queued, without
/// mistaking a cooperative scheduling yield for an empty queue.
fn published_events(mut events: WalletEventStream) -> Result<Vec<WalletEvent>, FixtureError> {
    let mut published = Vec::new();
    while let Some(Some(event)) = tokio::task::unconstrained(events.next()).now_or_never() {
        if matches!(event, WalletEvent::Lagged { .. }) {
            return Err(FixtureError::Fixture(
                "the TEX event subscription lost events",
            ));
        }
        published.push(event);
    }
    Ok(published)
}

fn idempotency_key(key: &str) -> Result<IdempotencyKey, FixtureError> {
    IdempotencyKey::try_from(key).map_err(|_| FixtureError::Fixture("idempotency key"))
}

/// Locking script of the wallet's ephemeral (ZIP 320) address at `index`.
fn ephemeral_script(funded: &FundedChain, index: u32) -> Result<Vec<u8>, FixtureError> {
    let ufvk = zally_keys::derive_ufvk(
        funded.base.network,
        &funded.base.seed,
        zip32::AccountId::ZERO,
    )
    .map_err(|_| FixtureError::Fixture("viewing key"))?;
    let address_index =
        NonHardenedChildIndex::from_index(index).ok_or(FixtureError::Fixture("address index"))?;
    let address = ufvk
        .p2pkh()
        .ok_or(FixtureError::Fixture("transparent viewing key"))?
        .derive_ephemeral_ivk()
        .and_then(|ivk| ivk.derive_ephemeral_address(address_index))
        .map_err(|_| FixtureError::Fixture("ephemeral address"))?;
    Ok(Script::from(address.script()).0.0)
}

fn nu7_transaction_id(raw_tx: &[u8]) -> TxId {
    Transaction::read(raw_tx, BranchId::Nu7).map_or(TxId::from_bytes([0; 32]), |transaction| {
        TxId::from_bytes(*transaction.txid().as_ref())
    })
}
