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
use zcash_transparent::address::{Script, TransparentAddress};

use super::ironwood_note_fixtures::{foreign_sapling_address, regtest_with_nu8_at};
use super::reorg_fixtures::{
    ChainWallet, FixtureError, PRE_FUNDING_TIP_HEIGHT, SPEND_TIP_HEIGHT, funded_chain_on,
    paid_fee_zat, regtest_with_nu7_from_height_one, spent_output_zat, sync_to_tip,
    transaction_id_submitter,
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
    let nu7_activation_height = SPEND_TIP_HEIGHT + 1;
    let base = wallet_with_spendable_note(
        regtest_with_nu7_at(nu7_activation_height)?,
        nu7_activation_height - 2,
    )
    .await?;
    let recipient = transparent_recipient(base.network);

    let before_activation = preview(&base, recipient.clone()).await?;
    assert_eq!(
        before_activation.expiry_height(),
        BlockHeight::from(nu7_activation_height - 1 + BLOSSOM_DEFAULT_TX_EXPIRY_DELTA),
        "a target height below NU7 activation takes the pre-NU7 delta"
    );

    advance_and_sync(&base, nu7_activation_height - 1).await?;
    let at_activation = preview(&base, recipient.clone()).await?;
    let sent = send(&base, recipient).await?;

    let [paying] = sent.transactions.as_slice() else {
        return Err(FixtureError::Fixture(
            "a transparent payment is one transaction",
        ));
    };
    assert_eq!(
        at_activation.expiry_height(),
        BlockHeight::from(nu7_activation_height + NU7_DEFAULT_TX_EXPIRY_DELTA),
        "the first NU7 height takes the NU7 delta, not the delta of the tip's branch"
    );
    assert_eq!(at_activation.expiry_height(), expiry_of(paying));
    Ok(())
}

/// ZIP 219 closes the Sapling pool to new value from NU8. Notes already in it stay spendable,
/// also to another Sapling address, because such a payment only takes value out of the pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sapling_note_pays_sapling_and_transparent_recipients_at_nu8() -> Result<(), FixtureError>
{
    let nu8_activation_height = SPEND_TIP_HEIGHT + 1;
    let network = regtest_with_nu8_at(nu8_activation_height);
    for recipient in [transparent_recipient(network), sapling_recipient(network)?] {
        let base = wallet_with_spendable_note(network, SPEND_TIP_HEIGHT).await?;

        let preview = preview(&base, recipient.clone()).await?;
        let sent = send(&base, recipient).await?;

        let [paying] = sent.transactions.as_slice() else {
            return Err(FixtureError::Fixture("the payment is one transaction"));
        };
        assert_eq!(paying.consensus_branch_id(), BranchId::Nu8);
        let sapling_balance_zat = paying
            .sapling_bundle()
            .map(|bundle| i64::from(*bundle.value_balance()));
        assert!(
            sapling_balance_zat.is_some_and(|balance_zat| balance_zat >= 0),
            "the payment adds nothing to the Sapling pool: {sapling_balance_zat:?}"
        );
        assert_eq!(preview.fee_zat().as_u64(), sent.fee_zat()?);
        assert_eq!(preview.expiry_height(), expiry_of(paying));
    }
    Ok(())
}

/// Every upgrade through NU6.3 activates at height 1 and NU7 at `nu7_activation_height`.
#[allow(
    clippy::expect_used,
    reason = "the activation table is a literal in upgrade order"
)]
fn regtest_with_nu7_at(nu7_activation_height: u32) -> Result<Network, FixtureError> {
    let Network::Regtest(_) = regtest_with_nu7_from_height_one() else {
        return Err(FixtureError::Fixture("the fixture network is Regtest"));
    };
    let local = LocalNetwork::new(&[
        (
            zcash_protocol::consensus::NetworkUpgrade::Nu6_3,
            1u32.into(),
        ),
        (
            zcash_protocol::consensus::NetworkUpgrade::Nu7,
            nu7_activation_height.into(),
        ),
    ])
    .expect("the Regtest activation table is ordered");
    Ok(Network::Regtest(local))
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
    fn fee_zat(&self) -> Result<u64, FixtureError> {
        self.transactions
            .iter()
            .map(|transaction| {
                paid_fee_zat(transaction, |outpoint| {
                    self.transactions
                        .iter()
                        .find_map(|funding| spent_output_zat(funding, outpoint))
                })
            })
            .sum()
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
                .vout()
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

fn sapling_recipient(network: Network) -> Result<PaymentRecipient, FixtureError> {
    Ok(PaymentRecipient::SaplingAddress {
        encoded: foreign_sapling_address(network)
            .ok_or(FixtureError::Fixture("Sapling recipient"))?,
        network,
    })
}

fn zatoshis(zat: u64) -> Result<Zatoshis, FixtureError> {
    Zatoshis::try_from(zat).map_err(|_| FixtureError::Fixture("zatoshi value out of range"))
}
