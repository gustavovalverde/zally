//! `Wallet::send_payment_request` pays every payment of a ZIP-321 request in one transaction.
//!
//! The funded wallet holds one Sapling note, so each send spends that note and a later send
//! succeeds only if an earlier failure released it.

use sapling::keys::PreparedIncomingViewingKey;
use sapling::note_encryption::{Zip212Enforcement, try_sapling_note_decryption};
use zally_chain::SubmitterError;
use zally_core::{IdempotencyKey, Memo, Network, PaymentRecipient, TxId, Zatoshis};
use zally_keys::SeedMaterial;
use zally_storage::{ProposalRejectionKind, WalletStorage as _};
use zally_testkit::MockSubmitter;
use zally_wallet::{
    ParsedPayment, PaymentRequest, PaymentRequestRejectionKind, RetryPolicy,
    SendPaymentRequestPlan, WalletError,
};
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;
use zcash_transparent::address::{Script, TransparentAddress};

use super::reorg_fixtures::{
    ChainWallet, FixtureError, PRE_FUNDING_TIP_HEIGHT, SPEND_TIP_HEIGHT, chain_wallet,
    funded_chain_worth, parsed_transaction_id, sync_to_tip, transaction_id_submitter,
};

const PAYMENT_KEY: &str = "payout-batch-0001";
const NOTE_FUNDING_ZAT: u64 = 1_000_000;
/// Funds a note that covers the ZIP-317 fee of 300 Sapling outputs.
const LARGE_NOTE_FUNDING_ZAT: u64 = 2_000_000;
const FIRST_TRANSPARENT_HASH: [u8; 20] = [0x11; 20];
const SECOND_TRANSPARENT_HASH: [u8; 20] = [0x22; 20];
const SAPLING_MEMO: &[u8] = b"invoice 7";
/// Sapling payments that, with the spend and the change, exceed the 300 Sapling spends and
/// outputs ZIP 218 lets one transaction carry.
const OVER_LIMIT_SAPLING_PAYMENT_COUNT: usize = 300;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_request_pays_every_recipient_in_one_transaction() -> Result<(), FixtureError> {
    let base = wallet_with_spendable_note(NOTE_FUNDING_ZAT).await?;
    let recipients = Recipients::on(base.network)?;
    let typed = PaymentRequest::from_payments(
        vec![
            ParsedPayment::new(recipients.first_transparent.clone(), zatoshis(30_000)?),
            ParsedPayment::new(recipients.second_transparent.clone(), zatoshis(40_000)?),
            ParsedPayment::new(recipients.sapling.clone(), zatoshis(50_000)?)
                .with_memo(sapling_memo()?),
        ],
        base.network,
    )?;
    let request = PaymentRequest::from_uri(&typed.to_uri()?, base.network)?;

    let preview = base
        .wallet
        .propose_payment_request(base.account_id, &request)
        .await?;
    assert_eq!(preview.network(), base.network);
    assert_eq!(preview.payment_count(), 3);
    assert_eq!(preview.total_zat(), zatoshis(120_000)?);

    let submitter = transaction_id_submitter(base.network);
    let outcome = base
        .wallet
        .send_payment_request(SendPaymentRequestPlan::new(
            base.account_id,
            payment_key()?,
            request,
            &submitter,
        ))
        .await?;

    let raw_transactions = submitter.handle().submitted_bytes();
    let [raw] = raw_transactions.as_slice() else {
        return Err(FixtureError::Fixture(
            "the request must be paid by exactly one transaction",
        ));
    };
    assert_eq!(parsed_transaction_id(raw), outcome.tx_id());
    let paid = PaidOutputs::read(raw, &recipients.sapling_ivk)?;
    assert_eq!(paid.transparent.len(), 2);
    assert!(
        paid.transparent
            .contains(&(script_of(FIRST_TRANSPARENT_HASH), 30_000))
    );
    assert!(
        paid.transparent
            .contains(&(script_of(SECOND_TRANSPARENT_HASH), 40_000))
    );
    assert_eq!(
        paid.sapling_output_count, 2,
        "one Sapling payment and the change"
    );
    let [(received_zat, memo)] = paid.sapling_received.as_slice() else {
        return Err(FixtureError::Fixture(
            "the Sapling recipient must receive exactly one output",
        ));
    };
    assert_eq!(*received_zat, 50_000);
    assert!(memo.starts_with(SAPLING_MEMO));
    assert_eq!(
        paid.fee_zat,
        preview.fee_zat().as_u64(),
        "the preview reports the fee the transaction pays"
    );
    assert_eq!(
        outcome.signed.fee_zat.as_u64(),
        paid.fee_zat,
        "the outcome reports the fee the transaction pays"
    );
    assert_eq!(
        base.storage
            .find_idempotent_submission(&payment_key()?)
            .await?,
        Some(outcome.tx_id())
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_after_a_failed_submit_pays_nothing_new() -> Result<(), FixtureError> {
    let base = wallet_with_spendable_note(NOTE_FUNDING_ZAT).await?;
    let recipients = Recipients::on(base.network)?;
    let submitter = transaction_id_submitter(base.network);
    submitter
        .handle()
        .fail_submit_next(1, || SubmitterError::Unavailable {
            reason: "node unreachable".to_owned(),
        });

    let first = pay(&base, two_payments(&recipients, 30_000)?, &submitter).await;
    assert!(
        matches!(&first, Err(error) if error.is_retryable()),
        "the failed submit surfaces as a retryable error: {first:?}"
    );
    let bound = base
        .storage
        .find_idempotent_submission(&payment_key()?)
        .await?
        .ok_or(FixtureError::Fixture("the key was bound before the submit"))?;

    let retried = pay(&base, two_payments(&recipients, 30_000)?, &submitter).await?;
    assert_eq!(
        retried.tx_id(),
        bound,
        "the retry submits the bound transaction"
    );

    let changed = pay(&base, two_payments(&recipients, 45_000)?, &submitter).await?;
    assert_eq!(
        changed.tx_id(),
        bound,
        "a changed request under a bound key returns the first transaction"
    );
    assert_eq!(
        submitted_tx_ids(&submitter),
        vec![bound, bound],
        "every submission carried the one bound transaction"
    );
    let raw = submitter
        .handle()
        .submitted_bytes()
        .pop()
        .ok_or(FixtureError::Fixture("the retry submitted the transaction"))?;
    let fee_zat = PaidOutputs::read(&raw, &recipients.sapling_ivk)?.fee_zat;
    assert!(fee_zat > 0);
    for outcome in [&retried, &changed] {
        assert_eq!(
            outcome.signed.fee_zat.as_u64(),
            fee_zat,
            "a retry reports the fee of the bound transaction"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfundable_request_leaves_no_lock_or_ledger_row() -> Result<(), FixtureError> {
    let base = wallet_with_spendable_note(NOTE_FUNDING_ZAT).await?;
    let recipients = Recipients::on(base.network)?;
    let submitter = transaction_id_submitter(base.network);

    let refused = pay(&base, two_payments(&recipients, 600_000)?, &submitter).await;
    assert!(
        matches!(&refused, Err(WalletError::InsufficientBalance { .. })),
        "two payments above the balance are refused: {refused:?}"
    );
    assert_nothing_recorded(&base, &submitter).await?;

    let paid = pay(&base, two_payments(&recipients, 30_000)?, &submitter).await?;
    assert_eq!(
        submitted_tx_ids(&submitter),
        vec![paid.tx_id()],
        "the same key and note pay a smaller request"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_over_the_zip_218_limit_leaves_no_lock_or_ledger_row() -> Result<(), FixtureError>
{
    let base = wallet_with_spendable_note(LARGE_NOTE_FUNDING_ZAT).await?;
    let recipients = Recipients::on(base.network)?;
    let submitter = transaction_id_submitter(base.network);
    let over_limit = PaymentRequest::from_payments(
        (0..OVER_LIMIT_SAPLING_PAYMENT_COUNT)
            .map(|_| {
                zatoshis(1_000)
                    .map(|amount_zat| ParsedPayment::new(recipients.sapling.clone(), amount_zat))
            })
            .collect::<Result<Vec<_>, _>>()?,
        base.network,
    )?;

    let previewed = base
        .wallet
        .propose_payment_request(base.account_id, &over_limit)
        .await;
    assert!(
        is_over_shielded_limit(&previewed),
        "the preview refuses the request: {previewed:?}"
    );
    let refused = pay(&base, over_limit, &submitter).await;
    assert!(
        is_over_shielded_limit(&refused),
        "the send refuses the request: {refused:?}"
    );
    assert_nothing_recorded(&base, &submitter).await?;

    let paid = pay(&base, two_payments(&recipients, 30_000)?, &submitter).await?;
    assert_eq!(submitted_tx_ids(&submitter), vec![paid.tx_id()]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_refuses_a_request_that_needs_two_transactions() -> Result<(), FixtureError> {
    let base = wallet_with_spendable_note(NOTE_FUNDING_ZAT).await?;
    let recipients = Recipients::on(base.network)?;
    let tex_request = || -> Result<zip321::TransactionRequest, FixtureError> {
        let tex = zcash_keys::address::Address::Tex(FIRST_TRANSPARENT_HASH)
            .to_zcash_address(&base.network.to_parameters());
        let amount_zat = zcash_protocol::value::Zatoshis::from_u64(10_000)
            .map_err(|_| FixtureError::Fixture("TEX amount"))?;
        let payment = zip321::Payment::new(tex, Some(amount_zat), None, None, None, Vec::new())
            .map_err(|_| FixtureError::Fixture("TEX payment"))?;
        zip321::TransactionRequest::new(vec![payment])
            .map_err(|_| FixtureError::Fixture("TEX request"))
    };

    let previewed = base
        .storage
        .propose_payments(base.account_id, tex_request()?)
        .await;
    let prepared = base
        .storage
        .prepare_payments(base.account_id, tex_request()?, &base.seed)
        .await;
    for outcome in [previewed.map(|_| ()), prepared.map(|_| ())] {
        assert!(
            matches!(
                outcome,
                Err(zally_storage::StorageError::ProposalRejected {
                    kind: ProposalRejectionKind::Other,
                    ..
                })
            ),
            "storage pays a request with one transaction or none"
        );
    }

    let submitter = transaction_id_submitter(base.network);
    let paid = pay(&base, two_payments(&recipients, 30_000)?, &submitter).await?;
    assert_eq!(
        submitted_tx_ids(&submitter),
        vec![paid.tx_id()],
        "the refused proposal released the note it locked"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tex_recipient_is_refused_before_anything_is_recorded() -> Result<(), FixtureError> {
    let base = chain_wallet(10).await?;
    let recipients = Recipients::on(base.network)?;
    let submitter = MockSubmitter::accepting(base.network);
    let tex = PaymentRecipient::TexAddress {
        encoded: zcash_keys::address::Address::Tex(FIRST_TRANSPARENT_HASH)
            .encode(&base.network.to_parameters()),
        network: base.network,
    };
    let request = PaymentRequest::from_payments(
        vec![
            ParsedPayment::new(recipients.sapling.clone(), zatoshis(10_000)?),
            ParsedPayment::new(tex, zatoshis(10_000)?),
        ],
        base.network,
    )?;

    let previewed = base
        .wallet
        .propose_payment_request(base.account_id, &request)
        .await;
    let refused = pay(&base, request, &submitter).await;
    for outcome in [previewed.map(|_| ()), refused.map(|_| ())] {
        assert!(
            matches!(
                outcome,
                Err(WalletError::PaymentRequestRejected {
                    payment_index: Some(1),
                    kind: PaymentRequestRejectionKind::TexRecipient,
                })
            ),
            "a TEX payment would split the request across two transactions"
        );
    }
    assert_nothing_recorded(&base, &submitter).await?;
    Ok(())
}

/// What a submitted transaction pays, read from its bytes.
struct PaidOutputs {
    /// `scriptPubKey` bytes and value of each transparent output.
    transparent: Vec<(Vec<u8>, u64)>,
    sapling_output_count: usize,
    /// Value and memo of each Sapling output the recipient's key decrypts.
    sapling_received: Vec<(u64, [u8; 512])>,
    fee_zat: u64,
}

impl PaidOutputs {
    /// Reads a transaction that spends Sapling notes only and carries no Orchard bundle.
    fn read(raw: &[u8], sapling_ivk: &PreparedIncomingViewingKey) -> Result<Self, FixtureError> {
        let transaction = Transaction::read(raw, BranchId::Nu7)?;
        if transaction.orchard_bundle().is_some() {
            return Err(FixtureError::Fixture("unexpected Orchard bundle"));
        }
        let transparent: Vec<(Vec<u8>, u64)> = transaction
            .transparent_bundle()
            .ok_or(FixtureError::Fixture("no transparent outputs"))?
            .vout
            .iter()
            .map(|output| {
                (
                    output.script_pubkey().0.0.clone(),
                    output.value().into_u64(),
                )
            })
            .collect();
        let sapling_bundle = transaction
            .sapling_bundle()
            .ok_or(FixtureError::Fixture("no Sapling bundle"))?;
        let sapling_received = sapling_bundle
            .shielded_outputs()
            .iter()
            .filter_map(|output| {
                try_sapling_note_decryption(sapling_ivk, output, Zip212Enforcement::On)
            })
            .map(|(note, _, memo)| (note.value().inner(), memo))
            .collect();
        let transparent_out_zat: u64 = transparent.iter().map(|(_, amount_zat)| amount_zat).sum();
        let fee_zat = i64::from(*sapling_bundle.value_balance())
            .checked_sub(i64::try_from(transparent_out_zat).unwrap_or(i64::MAX))
            .and_then(|fee_zat| u64::try_from(fee_zat).ok())
            .ok_or(FixtureError::Fixture(
                "outputs exceed the Sapling value spent",
            ))?;
        Ok(Self {
            transparent,
            sapling_output_count: sapling_bundle.shielded_outputs().len(),
            sapling_received,
            fee_zat,
        })
    }
}

/// Addresses of another wallet, and the key that decrypts its Sapling outputs.
struct Recipients {
    first_transparent: PaymentRecipient,
    second_transparent: PaymentRecipient,
    sapling: PaymentRecipient,
    sapling_ivk: PreparedIncomingViewingKey,
}

impl Recipients {
    fn on(network: Network) -> Result<Self, FixtureError> {
        let seed = SeedMaterial::from_raw_bytes(vec![0x42; 32])
            .map_err(|_| FixtureError::Fixture("recipient seed"))?;
        let ufvk = zally_keys::derive_ufvk(network, &seed, zip32::AccountId::ZERO)
            .map_err(|_| FixtureError::Fixture("recipient viewing key"))?;
        let sapling_key = ufvk
            .sapling()
            .ok_or(FixtureError::Fixture("recipient has no Sapling key"))?;
        let (_, sapling_address) = sapling_key.default_address();
        let params = network.to_parameters();
        let transparent = |hash| PaymentRecipient::TransparentAddress {
            encoded: zcash_keys::address::Address::Transparent(TransparentAddress::PublicKeyHash(
                hash,
            ))
            .encode(&params),
            network,
        };
        Ok(Self {
            first_transparent: transparent(FIRST_TRANSPARENT_HASH),
            second_transparent: transparent(SECOND_TRANSPARENT_HASH),
            sapling: PaymentRecipient::SaplingAddress {
                encoded: zcash_keys::address::Address::from(sapling_address).encode(&params),
                network,
            },
            sapling_ivk: PreparedIncomingViewingKey::new(
                &sapling_key.to_ivk(zip32::Scope::External),
            ),
        })
    }
}

/// A wallet with one mined Sapling note, funded by a transparent UTXO worth `funding_zat`,
/// submitting without retrying so every submit error reaches the caller.
async fn wallet_with_spendable_note(funding_zat: u64) -> Result<ChainWallet, FixtureError> {
    let funded = funded_chain_worth(
        PRE_FUNDING_TIP_HEIGHT,
        zally_core::TransparentGapLimit::DEFAULT,
        funding_zat,
    )
    .await?;
    let base = funded.base;
    base.chain_handle
        .advance_tip(zally_core::BlockHeight::from(SPEND_TIP_HEIGHT));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    base.wallet.set_retry_policy(RetryPolicy::none());
    Ok(base)
}

/// A transparent and a Sapling payment of `amount_zat` each.
fn two_payments(recipients: &Recipients, amount_zat: u64) -> Result<PaymentRequest, FixtureError> {
    let network = recipients.sapling.network();
    Ok(PaymentRequest::from_payments(
        vec![
            ParsedPayment::new(recipients.first_transparent.clone(), zatoshis(amount_zat)?),
            ParsedPayment::new(recipients.sapling.clone(), zatoshis(amount_zat)?),
        ],
        network,
    )?)
}

async fn pay(
    base: &ChainWallet,
    request: PaymentRequest,
    submitter: &MockSubmitter,
) -> Result<zally_wallet::SendOutcome, WalletError> {
    let key = IdempotencyKey::try_from(PAYMENT_KEY).map_err(|_| {
        WalletError::PaymentRequestParseFailed {
            reason: "idempotency key".into(),
        }
    })?;
    base.wallet
        .send_payment_request(SendPaymentRequestPlan::new(
            base.account_id,
            key,
            request,
            submitter,
        ))
        .await
}

async fn assert_nothing_recorded(
    base: &ChainWallet,
    submitter: &MockSubmitter,
) -> Result<(), FixtureError> {
    assert_eq!(submitter.handle().submission_count(), 0);
    assert_eq!(
        base.storage
            .find_idempotent_submission(&payment_key()?)
            .await?,
        None,
        "a refused request binds no key"
    );
    assert!(
        base.wallet
            .get_pending_transparent_inputs(base.account_id)
            .await?
            .inputs
            .is_empty(),
        "a refused request leaves no pending inputs"
    );
    Ok(())
}

fn is_over_shielded_limit<T>(outcome: &Result<T, WalletError>) -> bool {
    matches!(
        outcome,
        Err(WalletError::ProposalRejected {
            kind: ProposalRejectionKind::ShieldedLimitExceeded { .. },
            ..
        })
    )
}

fn submitted_tx_ids(submitter: &MockSubmitter) -> Vec<TxId> {
    submitter
        .handle()
        .submitted_bytes()
        .iter()
        .map(|raw| parsed_transaction_id(raw))
        .collect()
}

fn script_of(hash: [u8; 20]) -> Vec<u8> {
    Script::from(TransparentAddress::PublicKeyHash(hash).script())
        .0
        .0
}

fn sapling_memo() -> Result<Memo, FixtureError> {
    Memo::from_bytes(SAPLING_MEMO).map_err(|_| FixtureError::Fixture("memo"))
}

fn payment_key() -> Result<IdempotencyKey, FixtureError> {
    IdempotencyKey::try_from(PAYMENT_KEY).map_err(|_| FixtureError::Fixture("idempotency key"))
}

fn zatoshis(zat: u64) -> Result<Zatoshis, FixtureError> {
    Zatoshis::try_from(zat).map_err(|_| FixtureError::Fixture("zatoshi value out of range"))
}
