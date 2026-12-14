//! `Wallet::propose` previews the transactions a send at the same tip signs.
//!
//! Each test previews a payment, sends the same payment without moving the tip, and compares
//! the preview with the submitted transactions: the recipient amount and count, the fee summed
//! over every transaction, and the expiry height.

use zally_core::{BlockHeight, IdempotencyKey, Network, PaymentRecipient, Zatoshis};
use zally_wallet::{Proposal, ProposalPlan, RetryPolicy, SendOutcome, SendPaymentPlan};
use zcash_primitives::transaction::Transaction;
use zcash_primitives::transaction::builder::{
    BLOSSOM_DEFAULT_TX_EXPIRY_DELTA, NU7_DEFAULT_TX_EXPIRY_DELTA,
};
use zcash_protocol::consensus::BranchId;
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_protocol::value::{BalanceError, Zatoshis as UpstreamZatoshis};
use zcash_transparent::address::{Script, TransparentAddress};
use zcash_transparent::bundle::OutPoint;

use super::reorg_fixtures::{
    ChainWallet, FixtureError, PRE_FUNDING_TIP_HEIGHT, SPEND_TIP_HEIGHT, funded_chain_on,
    regtest_with_nu7_from_height_one, sync_to_tip, transaction_id_submitter,
};

const TRANSPARENT_RECIPIENT_HASH: [u8; 20] = [0x31; 20];
const TEX_RECIPIENT_HASH: [u8; 20] = [0x5e; 20];
const PAYMENT_ZAT: u64 = 30_000;
const NOTE_FUNDING_ZAT: u64 = 1_000_000;
const PAYMENT_KEY: &str = "preview-payout-0001";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_reports_the_payment_fee_and_expiry_the_send_signs() -> Result<(), FixtureError> {
    let base =
        wallet_with_spendable_note(regtest_with_nu7_from_height_one(), SPEND_TIP_HEIGHT).await?;
    let recipient = transparent_recipient(base.network);

    let preview = preview(&base, recipient.clone()).await?;
    let sent = send(&base, recipient).await?;

    assert_eq!(preview.total_zat(), zatoshis(PAYMENT_ZAT)?);
    assert_eq!(preview.output_count(), 1);
    let [paying] = sent.transactions.as_slice() else {
        return Err(FixtureError::Fixture(
            "a transparent payment is one transaction",
        ));
    };
    assert_eq!(
        paid_to(paying, TRANSPARENT_RECIPIENT_HASH),
        vec![PAYMENT_ZAT],
        "the send pays the previewed amount"
    );
    assert_eq!(preview.fee_zat().as_u64(), sent.fee_zat()?);
    assert_eq!(preview.expiry_height(), expiry_of(paying));
    assert_eq!(
        preview.expiry_height(),
        sent.outcome.signed.tx_expiry_height
    );
    assert_eq!(
        preview.expiry_height(),
        BlockHeight::from(SPEND_TIP_HEIGHT + 1 + NU7_DEFAULT_TX_EXPIRY_DELTA)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tex_preview_reports_the_recipient_and_the_fee_of_both_transactions()
-> Result<(), FixtureError> {
    let base =
        wallet_with_spendable_note(regtest_with_nu7_from_height_one(), SPEND_TIP_HEIGHT).await?;
    let recipient = PaymentRecipient::TexAddress {
        encoded: zcash_keys::address::Address::Tex(TEX_RECIPIENT_HASH)
            .encode(&base.network.to_parameters()),
        network: base.network,
    };

    let preview = preview(&base, recipient.clone()).await?;
    let sent = send(&base, recipient).await?;

    let [funding, paying] = sent.transactions.as_slice() else {
        return Err(FixtureError::Fixture("a TEX payment is two transactions"));
    };
    assert_eq!(
        paid_to(paying, TEX_RECIPIENT_HASH),
        vec![PAYMENT_ZAT],
        "the second transaction pays the TEX recipient"
    );
    assert_eq!(
        preview.total_zat(),
        zatoshis(PAYMENT_ZAT)?,
        "the total excludes the ephemeral output that funds the second transaction"
    );
    assert_eq!(
        preview.output_count(),
        1,
        "the ephemeral output is no payment"
    );
    assert_eq!(
        preview.fee_zat().as_u64(),
        sent.fee_zat()?,
        "the fee covers both transactions"
    );
    assert_eq!(preview.expiry_height(), expiry_of(paying));
    assert_eq!(preview.expiry_height(), expiry_of(funding));
    assert_eq!(
        preview.expiry_height(),
        sent.outcome.signed.tx_expiry_height
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_takes_the_expiry_delta_of_the_upgrade_its_target_height_activates()
-> Result<(), FixtureError> {
    let nu7_activation = SPEND_TIP_HEIGHT + 1;
    let base = wallet_with_spendable_note(regtest_with_nu7_at(nu7_activation)?, nu7_activation - 2)
        .await?;
    let recipient = transparent_recipient(base.network);

    let before_activation = preview(&base, recipient.clone()).await?;
    assert_eq!(
        before_activation.expiry_height(),
        BlockHeight::from(nu7_activation - 1 + BLOSSOM_DEFAULT_TX_EXPIRY_DELTA),
        "a target height below NU7 activation takes the pre-NU7 delta"
    );

    advance_and_sync(&base, nu7_activation - 1).await?;
    let at_activation = preview(&base, recipient.clone()).await?;
    let sent = send(&base, recipient).await?;

    let [paying] = sent.transactions.as_slice() else {
        return Err(FixtureError::Fixture(
            "a transparent payment is one transaction",
        ));
    };
    assert_eq!(
        at_activation.expiry_height(),
        BlockHeight::from(nu7_activation + NU7_DEFAULT_TX_EXPIRY_DELTA),
        "the first NU7 height takes the NU7 delta, not the delta of the tip's branch"
    );
    assert_eq!(at_activation.expiry_height(), expiry_of(paying));
    Ok(())
}

/// Every upgrade through NU6.3 activates at height 1 and NU7 at `nu7_activation`.
fn regtest_with_nu7_at(nu7_activation: u32) -> Result<Network, FixtureError> {
    let Network::Regtest(every_upgrade_at_one) = regtest_with_nu7_from_height_one() else {
        return Err(FixtureError::Fixture("the fixture network is Regtest"));
    };
    Ok(Network::Regtest(LocalNetwork {
        nu7: Some(zcash_protocol::consensus::BlockHeight::from_u32(
            nu7_activation,
        )),
        ..every_upgrade_at_one
    }))
}

/// A wallet on `network` with one mined Sapling note, synced to `tip_height`.
async fn wallet_with_spendable_note(
    network: Network,
    tip_height: u32,
) -> Result<ChainWallet, FixtureError> {
    let funded = funded_chain_on(
        network,
        PRE_FUNDING_TIP_HEIGHT,
        zally_core::TransparentGapLimit::DEFAULT,
        NOTE_FUNDING_ZAT,
    )
    .await?;
    let base = funded.base;
    advance_and_sync(&base, tip_height).await?;
    base.wallet.set_retry_policy(RetryPolicy::none());
    Ok(base)
}

async fn advance_and_sync(base: &ChainWallet, tip_height: u32) -> Result<(), FixtureError> {
    base.chain_handle.advance_tip(BlockHeight::from(tip_height));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await
}

async fn preview(
    base: &ChainWallet,
    recipient: PaymentRecipient,
) -> Result<Proposal, FixtureError> {
    Ok(base
        .wallet
        .propose(ProposalPlan::conventional(
            base.account_id,
            recipient,
            zatoshis(PAYMENT_ZAT)?,
            None,
        ))
        .await?)
}

/// A send and the transactions it submitted, in submission order.
struct Sent {
    outcome: SendOutcome,
    transactions: Vec<Transaction>,
}

impl Sent {
    /// Fee of every submitted transaction together, valuing each transparent input from the
    /// submitted output it spends.
    fn fee_zat(&self) -> Result<u64, FixtureError> {
        self.transactions
            .iter()
            .map(|transaction| {
                transaction
                    .fee_paid(|outpoint| Ok::<_, BalanceError>(self.submitted_output(outpoint)))
                    .ok()
                    .flatten()
                    .map(UpstreamZatoshis::into_u64)
                    .ok_or(FixtureError::Fixture(
                        "a transaction spends an unknown output",
                    ))
            })
            .sum()
    }

    fn submitted_output(&self, outpoint: &OutPoint) -> Option<UpstreamZatoshis> {
        let spent = self
            .transactions
            .iter()
            .find(|transaction| transaction.txid().as_ref() == outpoint.hash())?;
        let index = usize::try_from(outpoint.n()).ok()?;
        Some(spent.transparent_bundle()?.vout.get(index)?.value())
    }
}

async fn send(base: &ChainWallet, recipient: PaymentRecipient) -> Result<Sent, FixtureError> {
    let submitter = transaction_id_submitter(base.network);
    let outcome = base
        .wallet
        .send_payment(SendPaymentPlan::conventional(
            base.account_id,
            IdempotencyKey::try_from(PAYMENT_KEY)
                .map_err(|_| FixtureError::Fixture("idempotency key"))?,
            recipient,
            zatoshis(PAYMENT_ZAT)?,
            &submitter,
        ))
        .await?;
    let transactions = submitter
        .handle()
        .submitted_bytes()
        .iter()
        .map(|raw| Transaction::read(raw.as_slice(), BranchId::Nu7))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Sent {
        outcome,
        transactions,
    })
}

/// Values of the transparent outputs of `transaction` that pay `recipient_hash`.
fn paid_to(transaction: &Transaction, recipient_hash: [u8; 20]) -> Vec<u64> {
    let script = Script::from(TransparentAddress::PublicKeyHash(recipient_hash).script());
    transaction
        .transparent_bundle()
        .map_or_else(Vec::new, |bundle| {
            bundle
                .vout
                .iter()
                .filter(|output| *output.script_pubkey() == script)
                .map(|output| output.value().into_u64())
                .collect()
        })
}

fn expiry_of(transaction: &Transaction) -> BlockHeight {
    BlockHeight::from(u32::from(transaction.expiry_height()))
}

fn transparent_recipient(network: Network) -> PaymentRecipient {
    PaymentRecipient::TransparentAddress {
        encoded: zcash_keys::address::Address::Transparent(TransparentAddress::PublicKeyHash(
            TRANSPARENT_RECIPIENT_HASH,
        ))
        .encode(&network.to_parameters()),
        network,
    }
}

fn zatoshis(zat: u64) -> Result<Zatoshis, FixtureError> {
    Zatoshis::try_from(zat).map_err(|_| FixtureError::Fixture("zatoshi value out of range"))
}
