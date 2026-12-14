//! A funded wallet pays an independent wallet in a ZIP-321 batch, and that wallet reads the
//! payment's memo and sweeps the received pool back.

use std::str::FromStr as _;
use std::sync::Arc;

use zally_chain::{ChainSource as _, ZinderChainSource};
use zally_core::{AccountId, IdempotencyKey, Memo, Network, TxId, Zatoshis};
use zally_testkit::{TempWalletPath, init, require_live, require_network};
use zally_wallet::{
    ParsedPayment, PaymentRequest, SendPaymentRequestPlan, SendShieldedSweepPlan,
    ShieldedReceiveMemo, ShieldedReceiveRecord, ShieldedSweepPlan, SyncDriver, SyncDriverOptions,
    SyncHandle, SyncSnapshotStream, Wallet,
};

use super::{
    FundedZinderRoundTrip, SHIELDED_SPEND_CONFIRMATION_BLOCKS, TestError, create_wallet_at_tip,
    derive_unified_recipient, wait_until_at_tip_at_or_above,
};

const PAYEE_PAYMENT_ZAT: u64 = 70_000;
const SELF_PAYMENT_ZAT: u64 = 20_000;
const PAYEE_MEMO: &str = "zally regtest invoice 0001";

#[tokio::test]
#[ignore = "live test; see CLAUDE.md §Live Node Tests"]
async fn batch_payment_to_second_wallet_is_swept_back() -> Result<(), TestError> {
    let _guard = init();
    require_live()?;
    if !matches!(require_network()?, Network::Regtest(_)) {
        return Ok(());
    }

    let mut sender = FundedZinderRoundTrip::open().await?;
    sender.submit_transparent_funding().await?;
    sender.shield_transparent_funds().await?;
    let mut payee = Payee::open(&sender.chain, sender.network).await?;

    let batch_tx_id = send_batch(&mut sender, &mut payee).await?;
    let receipt =
        read_payee_receipt(&payee.wallet, payee.account_id, &sender.chain, batch_tx_id).await?;
    sweep_back(&mut sender, &mut payee, receipt).await?;

    payee.sync_handle.close().await?;
    sender.close().await?;
    Ok(())
}

/// Pays the payee and the sender's own address in one ZIP-321 transaction, retries the
/// send with the same key, and checks the sender's side once it is mined.
async fn send_batch(
    sender: &mut FundedZinderRoundTrip,
    payee: &mut Payee,
) -> Result<TxId, TestError> {
    let sender_before = sender.wallet.get_account_balance(sender.account_id).await?;
    let request = PaymentRequest::from_payments(
        vec![
            ParsedPayment::new(
                derive_unified_recipient(&payee.wallet, payee.account_id, sender.network).await?,
                zatoshis(PAYEE_PAYMENT_ZAT)?,
            )
            .with_memo(Memo::from_str(PAYEE_MEMO).map_err(unexpected)?),
            ParsedPayment::new(
                derive_unified_recipient(&sender.wallet, sender.account_id, sender.network).await?,
                zatoshis(SELF_PAYMENT_ZAT)?,
            ),
        ],
        sender.network,
    )?;
    let preview = sender
        .wallet
        .propose_payment_request(sender.account_id, &request)
        .await?;
    assert_eq!(preview.payment_count(), 2);
    assert_eq!(
        preview.total_zat().as_u64(),
        PAYEE_PAYMENT_ZAT + SELF_PAYMENT_ZAT
    );

    let batch_key = IdempotencyKey::try_from("t3-cross-wallet-batch")?;
    let batch = sender
        .wallet
        .send_payment_request(SendPaymentRequestPlan::new(
            sender.account_id,
            batch_key.clone(),
            request.clone(),
            &sender.submitter,
        ))
        .await?;
    assert_eq!(batch.signed.fee_zat, preview.fee_zat());
    let batch_retry = sender
        .wallet
        .send_payment_request(SendPaymentRequestPlan::new(
            sender.account_id,
            batch_key,
            request,
            &sender.submitter,
        ))
        .await?;
    assert_eq!(batch_retry.tx_id(), batch.tx_id());
    assert_eq!(batch_retry.signed.fee_zat, batch.signed.fee_zat);
    mine_and_sync(sender, payee).await?;

    let sender_after = sender.wallet.get_account_balance(sender.account_id).await?;
    assert_eq!(
        sender_before.total_zat().as_u64(),
        sender_after.total_zat().as_u64() + PAYEE_PAYMENT_ZAT + batch.signed.fee_zat.as_u64(),
        "the sender keeps its self-payment and change and pays only the payee and the fee"
    );
    let self_payment = receive_of(&sender.wallet, sender.account_id, batch.tx_id(), |note| {
        note.value.as_u64() == SELF_PAYMENT_ZAT
    })
    .await?;
    assert!(self_payment.spent_our_inputs);
    Ok(batch.tx_id())
}

/// Finds the payee's receipt of the batch as a spendable third-party transfer and retrieves
/// its memo from the chain source.
async fn read_payee_receipt(
    wallet: &Wallet,
    account_id: AccountId,
    chain: &ZinderChainSource,
    batch_tx_id: TxId,
) -> Result<ShieldedReceiveRecord, TestError> {
    let receipt = receive_of(wallet, account_id, batch_tx_id, |_| true).await?;
    assert_eq!(receipt.value.as_u64(), PAYEE_PAYMENT_ZAT);
    assert!(!receipt.is_change && !receipt.spent_our_inputs);
    assert_eq!(
        wallet.get_account_balance(account_id).await?.total_zat(),
        receipt.value,
        "the payee's only note is confirmed deeply enough to spend"
    );
    assert_eq!(
        wallet
            .get_shielded_receive_memo(account_id, &receipt)
            .await?,
        ShieldedReceiveMemo::NotRetrieved
    );
    assert_eq!(
        wallet
            .sync_shielded_receive_memo(account_id, &receipt, chain)
            .await?,
        ShieldedReceiveMemo::Text(PAYEE_MEMO.to_owned())
    );
    Ok(receipt)
}

/// Sweeps the payee's received pool to the sender for the approved quote, then retries the
/// sweep after it is mined.
async fn sweep_back(
    sender: &mut FundedZinderRoundTrip,
    payee: &mut Payee,
    receipt: ShieldedReceiveRecord,
) -> Result<(), TestError> {
    let sweep_plan = ShieldedSweepPlan::new(
        payee.account_id,
        receipt.pool,
        derive_unified_recipient(&sender.wallet, sender.account_id, sender.network).await?,
    );
    let quote = payee.wallet.propose_shielded_sweep(&sweep_plan).await?;
    assert_eq!(
        quote.total_zat().as_u64() + quote.fee_zat().as_u64(),
        receipt.value.as_u64(),
        "the sweep spends the whole received note"
    );
    let sweep_key = IdempotencyKey::try_from("t3-cross-wallet-sweep")?;
    let sweep = payee
        .wallet
        .send_shielded_sweep(SendShieldedSweepPlan::new(
            quote.clone(),
            sweep_key.clone(),
            &sender.submitter,
        ))
        .await?;
    assert_eq!(sweep.signed.fee_zat, quote.fee_zat());
    mine_and_sync(sender, payee).await?;

    let sweep_retry = payee
        .wallet
        .send_shielded_sweep(SendShieldedSweepPlan::new(
            quote.clone(),
            sweep_key,
            &sender.submitter,
        ))
        .await?;
    assert_eq!(sweep_retry.tx_id(), sweep.tx_id());
    assert_eq!(sweep_retry.signed.fee_zat, quote.fee_zat());
    assert_eq!(
        payee
            .wallet
            .get_account_balance(payee.account_id)
            .await?
            .total_zat(),
        Zatoshis::zero()
    );
    let swept = receive_of(&sender.wallet, sender.account_id, sweep.tx_id(), |_| true).await?;
    assert_eq!(swept.value, quote.total_zat());
    assert!(!swept.spent_our_inputs);
    Ok(())
}

struct Payee {
    /// Keeps the payee wallet's files on disk for the test's lifetime.
    _wallet_path: TempWalletPath,
    wallet: Wallet,
    account_id: AccountId,
    sync_handle: SyncHandle,
    sync_snapshots: SyncSnapshotStream,
}

impl Payee {
    async fn open(chain: &ZinderChainSource, network: Network) -> Result<Self, TestError> {
        let tip = chain.current_epoch().await?.settled_tip().height;
        let (wallet_path, wallet, account_id, _mnemonic, _birthday) =
            create_wallet_at_tip(chain, network, tip).await?;
        let sync_handle = SyncDriver::new(
            wallet.clone(),
            Arc::new(chain.clone()),
            SyncDriverOptions::default().with_poll_interval_ms(250),
        )?
        .sync_continuously();
        let sync_snapshots = sync_handle.observe_status();
        Ok(Self {
            _wallet_path: wallet_path,
            wallet,
            account_id,
            sync_handle,
            sync_snapshots,
        })
    }
}

async fn mine_and_sync(
    sender: &mut FundedZinderRoundTrip,
    payee: &mut Payee,
) -> Result<(), TestError> {
    sender
        .miner
        .generate_blocks(SHIELDED_SPEND_CONFIRMATION_BLOCKS)?;
    let tip = sender.miner.visible_tip_height()?;
    wait_until_at_tip_at_or_above(&mut sender.sync_snapshots, tip).await?;
    wait_until_at_tip_at_or_above(&mut payee.sync_snapshots, tip).await
}

async fn receive_of(
    wallet: &Wallet,
    account_id: AccountId,
    tx_id: TxId,
    matches: impl Fn(&ShieldedReceiveRecord) -> bool,
) -> Result<ShieldedReceiveRecord, TestError> {
    wallet
        .list_shielded_receives(account_id)
        .await?
        .into_iter()
        .find(|note| note.tx_id == tx_id && matches(note))
        .ok_or_else(|| TestError::Unexpected {
            reason: "mined transaction missing from the wallet's shielded receives".to_owned(),
        })
}

fn zatoshis(zat: u64) -> Result<Zatoshis, TestError> {
    Zatoshis::try_from(zat).map_err(unexpected)
}

fn unexpected(error: impl std::fmt::Display) -> TestError {
    TestError::Unexpected {
        reason: error.to_string(),
    }
}
