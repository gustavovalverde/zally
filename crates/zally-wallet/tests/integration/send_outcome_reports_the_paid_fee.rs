//! `SendOutcome::signed.fee_zat` is the fee the paying transaction pays, on the send that
//! builds it and on every retry that returns it, pending or mined.
//!
//! Each fee is checked against the submitted transaction's inputs and outputs.

use zally_core::{BlockHeight, IdempotencyKey, PaymentRecipient, TransparentGapLimit, Zatoshis};
use zally_storage::WalletStorage as _;
use zally_wallet::{SendOutcome, SendPaymentPlan};
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;
use zcash_transparent::address::TransparentAddress;
use zcash_transparent::bundle::OutPoint;

use super::reorg_fixtures::{
    ChainWallet, FixtureError, FundedChain, PRE_FUNDING_TIP_HEIGHT, SPEND_TIP_HEIGHT,
    TEX_RECIPIENT_HASH, TRANSPARENT_FUNDING_TX_ID, funded_chain_worth, paid_fee_zat, pay_tex,
    shield_into_sapling, spent_output_zat, sync_to_tip, transaction_id_submitter,
};

const FUNDING_ZAT: u64 = 1_000_000;
const PAYMENT_ZAT: u64 = 100_000;
const PAYMENT_KEY: &str = "fee-report-0001";
const TRANSPARENT_RECIPIENT_HASH: [u8; 20] = [0x33; 20];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shielding_reports_its_fee_when_sent_pending_and_mined() -> Result<(), FixtureError> {
    let funded = funded_chain(PRE_FUNDING_TIP_HEIGHT).await?;
    let base = &funded.base;
    let funding_outpoint = OutPoint::new(TRANSPARENT_FUNDING_TX_ID, 0);
    let fee_zat = paid_fee_zat(&funded.shielding, |outpoint| {
        (*outpoint == funding_outpoint).then_some(FUNDING_ZAT)
    })?;
    assert!(fee_zat > 0);
    assert_eq!(
        funded.shielding_outcome.signed.fee_zat.as_u64(),
        fee_zat,
        "the send reports the fee its transaction pays"
    );

    let pending_submitter = transaction_id_submitter(base.network);
    let pending =
        shield_into_sapling(base, funded.shielding_key.clone(), &pending_submitter).await?;
    assert_eq!(pending.tx_id(), funded.shielding_tx_id);
    assert_eq!(
        pending_submitter.handle().submission_count(),
        1,
        "a retry submits the pending transaction again"
    );
    assert_eq!(pending.signed.fee_zat.as_u64(), fee_zat);

    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    let mined_height = base
        .storage
        .list_send_steps(funded.shielding_tx_id)
        .await?
        .last()
        .and_then(|step| step.mined_height);
    assert_eq!(mined_height, Some(BlockHeight::from(funded.funding_height)));
    let mined_submitter = transaction_id_submitter(base.network);
    let mined = shield_into_sapling(base, funded.shielding_key.clone(), &mined_submitter).await?;
    assert_eq!(mined.tx_id(), funded.shielding_tx_id);
    assert_eq!(mined_submitter.handle().submission_count(), 0);
    assert_eq!(
        mined.signed.fee_zat.as_u64(),
        fee_zat,
        "a retry reports the fee of the mined transaction"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_reports_its_fee_when_sent_and_retried() -> Result<(), FixtureError> {
    let funded = spendable(funded_chain(PRE_FUNDING_TIP_HEIGHT).await?).await?;
    let base = &funded.base;
    let submitter = transaction_id_submitter(base.network);

    let sent = pay_transparent(base, &submitter).await?;
    let [raw] = submitter
        .handle()
        .submitted_bytes()
        .try_into()
        .map_err(|_| {
            FixtureError::Fixture("a payment to a transparent address submits one transaction")
        })?;
    let transaction = Transaction::read(raw.as_slice(), BranchId::Nu7)?;
    let fee_zat = paid_fee_zat(&transaction, |_| None)?;
    assert!(fee_zat > 0);
    assert_eq!(sent.signed.fee_zat.as_u64(), fee_zat);

    let retried = pay_transparent(base, &submitter).await?;
    assert_eq!(retried.tx_id(), sent.tx_id());
    assert_eq!(submitter.handle().submission_count(), 2);
    assert_eq!(retried.signed.fee_zat.as_u64(), fee_zat);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tex_payment_reports_the_fee_of_its_paying_step() -> Result<(), FixtureError> {
    let funded = spendable(funded_chain(PRE_FUNDING_TIP_HEIGHT).await?).await?;
    let base = &funded.base;
    let submitter = transaction_id_submitter(base.network);

    let sent = pay_tex(base, PAYMENT_KEY, TEX_RECIPIENT_HASH, &submitter).await?;
    let [funding_raw, paying_raw] = submitter
        .handle()
        .submitted_bytes()
        .try_into()
        .map_err(|_| FixtureError::Fixture("a TEX payment submits two steps"))?;
    let funding_step = Transaction::read(funding_raw.as_slice(), BranchId::Nu7)?;
    let paying_step = Transaction::read(paying_raw.as_slice(), BranchId::Nu7)?;
    assert_eq!(
        sent.tx_id().as_bytes(),
        paying_step.txid().as_ref(),
        "the send returns its paying step"
    );
    let funding_fee_zat = paid_fee_zat(&funding_step, |_| None)?;
    let paying_fee_zat = paid_fee_zat(&paying_step, |outpoint| {
        spent_output_zat(&funding_step, outpoint)
    })?;
    assert!(funding_fee_zat > 0 && paying_fee_zat > 0);
    assert_eq!(
        sent.signed.fee_zat.as_u64(),
        paying_fee_zat,
        "the outcome reports the paying step's fee and not the funding step's"
    );

    let retried = pay_tex(base, PAYMENT_KEY, TEX_RECIPIENT_HASH, &submitter).await?;
    assert_eq!(retried.tx_id(), sent.tx_id());
    assert_eq!(
        submitter.handle().submission_count(),
        4,
        "a retry submits both pending steps again"
    );
    assert_eq!(retried.signed.fee_zat.as_u64(), paying_fee_zat);
    Ok(())
}

async fn funded_chain(pre_funding_tip: u32) -> Result<FundedChain, FixtureError> {
    funded_chain_worth(pre_funding_tip, TransparentGapLimit::DEFAULT, FUNDING_ZAT).await
}

/// Advances the funded chain to [`SPEND_TIP_HEIGHT`], where its shielded note is spendable.
async fn spendable(funded: FundedChain) -> Result<FundedChain, FixtureError> {
    let base = &funded.base;
    base.chain_handle
        .advance_tip(BlockHeight::from(SPEND_TIP_HEIGHT));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    Ok(funded)
}

/// Pays [`PAYMENT_ZAT`] to a transparent address under [`PAYMENT_KEY`].
async fn pay_transparent(
    base: &ChainWallet,
    submitter: &zally_testkit::MockSubmitter,
) -> Result<SendOutcome, FixtureError> {
    let recipient = PaymentRecipient::TransparentAddress {
        encoded: zcash_keys::address::Address::Transparent(TransparentAddress::PublicKeyHash(
            TRANSPARENT_RECIPIENT_HASH,
        ))
        .encode(&base.network.to_parameters()),
        network: base.network,
    };
    let plan = SendPaymentPlan::conventional(
        base.account_id,
        IdempotencyKey::try_from(PAYMENT_KEY)
            .map_err(|_| FixtureError::Fixture("idempotency key"))?,
        recipient,
        Zatoshis::try_from(PAYMENT_ZAT).map_err(|_| FixtureError::Fixture("payment amount"))?,
        submitter,
    );
    Ok(base.wallet.send_payment(plan).await?)
}
