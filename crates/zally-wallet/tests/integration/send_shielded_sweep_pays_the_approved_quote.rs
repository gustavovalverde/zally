//! `Wallet::send_shielded_sweep` sends every spendable note of one pool, less the fee, only
//! when the sweep pays the amount and fee the caller approved.
//!
//! Most cases spend one Sapling note. The size test confirms a second batch of encrypted
//! notes between approval and signing. Each deposit fits in a block, but their sweep cannot.

use rand::{SeedableRng as _, rngs::StdRng};
use sapling::builder::{Builder as SaplingBuilder, BundleType as SaplingBundleType};
use sapling::circuit::{OutputParameters, SpendParameters};
use sapling::keys::PreparedIncomingViewingKey;
use sapling::note_encryption::{Zip212Enforcement, try_sapling_note_decryption};
use zally_chain::{ShieldedPool, SubmitterError};
use zally_core::{BlockHeight, IdempotencyKey, Memo, Network, PaymentRecipient, TxId, Zatoshis};
use zally_keys::SeedMaterial;
use zally_storage::{ProposalRejectionKind, ShieldedBlockLimit, WalletStorage as _};
use zally_testkit::MockSubmitter;
use zally_wallet::{
    ReserveForDispensePlan, RetryPolicy, SendOutcome, SendShieldedSweepPlan, ShieldedSweepPlan,
    ShieldedSweepQuote, ShieldedSweepRejectionKind, WalletError,
};
use zcash_primitives::transaction::{Authorized, Transaction, TransactionData};
use zcash_protocol::consensus::{BlockHeight as UpstreamBlockHeight, BranchId};
use zcash_protocol::value::ZatBalance;
use zcash_transparent::address::TransparentAddress;

use super::reorg_fixtures::{
    ChainWallet, FixtureError, chain_wallet, compact_transaction, parsed_transaction_id,
    sapling_trees_after, sync_to_tip, transaction_id_submitter, wallet_with_spendable_note,
};

const SWEEP_KEY: &str = "treasury-sweep-0001";
const NOTE_FUNDING_ZAT: u64 = 1_000_000;
/// Funds a Sapling note worth more than the ZIP-317 marginal fee and less than the fee of
/// sweeping it.
const FEE_ONLY_FUNDING_ZAT: u64 = 24_000;
const SWEEP_MEMO: &[u8] = b"treasury sweep";
const TEX_HASH: [u8; 20] = [0x33; 20];
/// One more Sapling note than ZIP 218 lets a block spend, so sweeping them all exceeds the
/// limit before the padded outputs are counted.
const OVERSIZED_NOTE_COUNT: usize = 301;
const FIRST_DEPOSIT_HEIGHT: u32 = 11;
const SECOND_DEPOSIT_HEIGHT: u32 = 32;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_pays_the_approved_amount_and_fee() -> Result<(), FixtureError> {
    let base = wallet_with_spendable_note(NOTE_FUNDING_ZAT).await?;
    let recipient = OutsideRecipient::on(base.network)?;
    let plan = recipient.sweep_of(&base).with_memo(sweep_memo()?);
    let sapling_zat = base
        .wallet
        .get_account_balance(base.account_id)
        .await?
        .sapling_zat;

    let quote = base.wallet.propose_shielded_sweep(&plan).await?;
    assert_eq!(quote.network(), base.network);
    assert_eq!(quote.sweep(), &plan);
    assert_eq!(
        quote,
        base.wallet.propose_shielded_sweep(&plan).await?,
        "a quote locks nothing, so a second quote selects the same note"
    );
    assert_eq!(
        quote.total_zat().as_u64() + quote.fee_zat().as_u64(),
        sapling_zat.as_u64(),
        "the sweep spends the whole pool"
    );

    let submitter = transaction_id_submitter(base.network);
    let outcome = sweep(&base, quote.clone(), &submitter).await?;

    let raw_transactions = submitter.handle().submitted_bytes();
    let [raw] = raw_transactions.as_slice() else {
        return Err(FixtureError::Fixture(
            "the sweep must be paid by exactly one transaction",
        ));
    };
    assert_eq!(parsed_transaction_id(raw), outcome.tx_id());
    let swept = SweptOutputs::read(raw, &recipient.ivk)?;
    let [(received_zat, memo)] = swept.received.as_slice() else {
        return Err(FixtureError::Fixture(
            "the recipient must receive exactly one output",
        ));
    };
    assert_eq!(*received_zat, quote.total_zat().as_u64());
    assert!(memo.starts_with(SWEEP_MEMO));
    assert_eq!(swept.fee_zat, quote.fee_zat().as_u64());
    assert_eq!(outcome.signed.fee_zat, quote.fee_zat());
    assert_eq!(
        base.storage
            .find_idempotent_submission(&sweep_key()?)
            .await?,
        Some(outcome.tx_id())
    );
    assert!(
        matches!(
            base.wallet.propose_shielded_sweep(&plan).await,
            Err(WalletError::InsufficientBalance { .. })
        ),
        "the swept note is spent"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_returns_the_bound_sweep_after_its_notes_are_spent() -> Result<(), FixtureError> {
    let base = wallet_with_spendable_note(NOTE_FUNDING_ZAT).await?;
    let plan = OutsideRecipient::on(base.network)?.sweep_of(&base);
    let quote = base.wallet.propose_shielded_sweep(&plan).await?;
    let submitter = transaction_id_submitter(base.network);
    submitter
        .handle()
        .fail_submit_next(1, || SubmitterError::Unavailable {
            reason: "node unreachable".to_owned(),
        });

    let first = sweep(&base, quote.clone(), &submitter).await;
    assert!(
        matches!(&first, Err(error) if error.is_retryable()),
        "the failed submit surfaces as a retryable error: {first:?}"
    );
    let bound = base
        .storage
        .find_idempotent_submission(&sweep_key()?)
        .await?
        .ok_or(FixtureError::Fixture("the key was bound before the submit"))?;
    assert!(
        matches!(
            base.wallet.propose_shielded_sweep(&plan).await,
            Err(WalletError::InsufficientBalance { .. })
        ),
        "the bound sweep spent the note, so no new quote exists"
    );

    let retried = sweep(&base, quote.clone(), &submitter).await?;
    assert_eq!(retried.tx_id(), bound, "the retry submits the bound sweep");
    let unrelated_approval = ShieldedSweepQuote::new(plan, zatoshis(1)?, zatoshis(1)?);
    let replayed = sweep(&base, unrelated_approval, &submitter).await?;
    assert_eq!(retried.signed.fee_zat, quote.fee_zat());
    assert_eq!(replayed.signed.fee_zat, quote.fee_zat());
    assert_eq!(
        replayed.tx_id(),
        bound,
        "a bound key returns its sweep without comparing the approval"
    );
    assert_eq!(
        submitted_tx_ids(&submitter),
        vec![bound, bound],
        "every submission carried the one bound sweep"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_quote_sends_nothing_and_releases_the_notes() -> Result<(), FixtureError> {
    let base = wallet_with_spendable_note(NOTE_FUNDING_ZAT).await?;
    let plan = OutsideRecipient::on(base.network)?.sweep_of(&base);
    let quote = base.wallet.propose_shielded_sweep(&plan).await?;
    let submitter = transaction_id_submitter(base.network);
    let total_zat = quote.total_zat().as_u64();
    let fee_zat = quote.fee_zat().as_u64();
    let stale_approvals = [
        ShieldedSweepQuote::new(plan.clone(), zatoshis(total_zat - 1_000)?, quote.fee_zat()),
        ShieldedSweepQuote::new(plan.clone(), zatoshis(total_zat + 1_000)?, quote.fee_zat()),
        ShieldedSweepQuote::new(plan.clone(), quote.total_zat(), zatoshis(fee_zat + 5_000)?),
    ];

    for approved in stale_approvals {
        let refused = sweep(&base, approved.clone(), &submitter).await;
        assert!(
            matches!(
                &refused,
                Err(WalletError::ProposalRejected {
                    kind: ProposalRejectionKind::QuoteChanged { total_zat, fee_zat },
                    ..
                }) if *total_zat == quote.total_zat() && *fee_zat == quote.fee_zat()
            ),
            "a sweep that differs from {approved:?} is refused with the current quote: {refused:?}"
        );
        assert_nothing_recorded(&base, &submitter).await?;
    }

    let swept = sweep(&base, quote, &submitter).await?;
    assert_eq!(
        submitted_tx_ids(&submitter),
        vec![swept.tx_id()],
        "the refused sweeps released the note they locked"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_pool_is_refused() -> Result<(), FixtureError> {
    let base = wallet_with_spendable_note(NOTE_FUNDING_ZAT).await?;
    let recipient = OutsideRecipient::on(base.network)?;
    let orchard = ShieldedSweepPlan::new(
        base.account_id,
        ShieldedPool::Orchard,
        recipient.address.clone(),
    );
    let submitter = transaction_id_submitter(base.network);

    let previewed = base.wallet.propose_shielded_sweep(&orchard).await;
    assert!(
        matches!(
            &previewed,
            Err(WalletError::InsufficientBalance { spendable_zat, .. })
                if *spendable_zat == Zatoshis::zero()
        ),
        "the Sapling note is never drawn into an Orchard sweep: {previewed:?}"
    );
    let approved = ShieldedSweepQuote::new(orchard, zatoshis(1)?, zatoshis(10_000)?);
    let refused = sweep(&base, approved, &submitter).await;
    assert!(
        matches!(&refused, Err(WalletError::InsufficientBalance { .. })),
        "{refused:?}"
    );
    assert_nothing_recorded(&base, &submitter).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_worth_no_more_than_the_fee_is_refused() -> Result<(), FixtureError> {
    let base = wallet_with_spendable_note(FEE_ONLY_FUNDING_ZAT).await?;
    let plan = OutsideRecipient::on(base.network)?.sweep_of(&base);
    let submitter = transaction_id_submitter(base.network);
    let sapling_zat = base
        .wallet
        .get_account_balance(base.account_id)
        .await?
        .sapling_zat;
    assert!(sapling_zat > Zatoshis::zero(), "the pool holds a note");

    let previewed = base.wallet.propose_shielded_sweep(&plan).await;
    assert!(
        matches!(
            &previewed,
            Err(WalletError::InsufficientBalance { requested_zat, spendable_zat })
                if *spendable_zat == sapling_zat && requested_zat > spendable_zat
        ),
        "a sweep that would only pay the fee is refused: {previewed:?}"
    );
    let approved = ShieldedSweepQuote::new(plan, zatoshis(1)?, sapling_zat);
    let refused = sweep(&base, approved, &submitter).await;
    assert!(
        matches!(&refused, Err(WalletError::InsufficientBalance { .. })),
        "{refused:?}"
    );
    assert_nothing_recorded(&base, &submitter).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_with_an_active_hold_is_not_swept() -> Result<(), FixtureError> {
    let base = wallet_with_spendable_note(NOTE_FUNDING_ZAT).await?;
    let plan = OutsideRecipient::on(base.network)?.sweep_of(&base);
    let quote = base.wallet.propose_shielded_sweep(&plan).await?;
    let submitter = transaction_id_submitter(base.network);
    let hold = base
        .wallet
        .reserve_for_dispense(ReserveForDispensePlan::new(
            base.account_id,
            zatoshis(10_000)?,
            idempotency_key("dispense-request-0001")?,
            idempotency_key("dispense-0001")?,
        ))
        .await?;

    let previewed = base.wallet.propose_shielded_sweep(&plan).await;
    let refused = sweep(&base, quote.clone(), &submitter).await;
    for outcome in [previewed.map(|_| ()), refused.map(|_| ())] {
        assert!(
            matches!(
                &outcome,
                Err(WalletError::ProposalRejected {
                    kind: ProposalRejectionKind::HoldsOutstanding { reserved_zat },
                    ..
                }) if *reserved_zat == hold.amount_zat
            ),
            "a sweep would spend the value the hold reserves: {outcome:?}"
        );
    }
    assert_nothing_recorded(&base, &submitter).await?;

    base.wallet.release_hold(hold.hold_id).await?;
    let swept = sweep(&base, quote, &submitter).await?;
    assert_eq!(submitted_tx_ids(&submitter), vec![swept.tx_id()]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tex_or_foreign_recipient_is_refused_before_anything_is_recorded()
-> Result<(), FixtureError> {
    let base = chain_wallet(10).await?;
    let submitter = MockSubmitter::accepting(base.network);
    let tex = PaymentRecipient::TexAddress {
        encoded: zcash_keys::address::Address::Tex(TEX_HASH).encode(&base.network.to_parameters()),
        network: base.network,
    };
    let encoded_for_mainnet = PaymentRecipient::TransparentAddress {
        encoded: zcash_keys::address::Address::Transparent(TransparentAddress::PublicKeyHash(
            TEX_HASH,
        ))
        .encode(&Network::Mainnet.to_parameters()),
        network: base.network,
    };
    for (recipient, expected) in [
        (tex, ShieldedSweepRejectionKind::TexRecipient),
        (
            encoded_for_mainnet,
            ShieldedSweepRejectionKind::RecipientNetworkMismatch,
        ),
    ] {
        let plan = ShieldedSweepPlan::new(base.account_id, ShieldedPool::Sapling, recipient);
        let previewed = base.wallet.propose_shielded_sweep(&plan).await;
        let approved = ShieldedSweepQuote::new(plan, zatoshis(1)?, zatoshis(10_000)?);
        let refused = sweep(&base, approved, &submitter).await;
        for outcome in [previewed.map(|_| ()), refused.map(|_| ())] {
            assert!(
                matches!(
                    &outcome,
                    Err(WalletError::ShieldedSweepRejected { kind }) if *kind == expected
                ),
                "expected {expected:?}: {outcome:?}"
            );
        }
    }
    assert_nothing_recorded(&base, &submitter).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deposits_that_push_an_approved_sweep_over_the_block_limit_require_a_smaller_payment()
-> Result<(), FixtureError> {
    let base = chain_wallet(FIRST_DEPOSIT_HEIGHT - 1).await?;
    base.wallet.set_retry_policy(RetryPolicy::none());
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    let first_count = OVERSIZED_NOTE_COUNT / 2;
    let first = sapling_deposit(&base, first_count, 7)?;
    base.chain_handle.mine_transactions(
        BlockHeight::from(FIRST_DEPOSIT_HEIGHT),
        vec![compact_transaction(&first, 0)?],
        sapling_trees_after(&[&first])?,
    );
    base.chain_handle
        .advance_tip(BlockHeight::from(SECOND_DEPOSIT_HEIGHT - 1));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    let plan = OutsideRecipient::on(base.network)?.sweep_of(&base);
    let stale_approval = base.wallet.propose_shielded_sweep(&plan).await?;
    let submitter = transaction_id_submitter(base.network);

    let second = sapling_deposit(&base, OVERSIZED_NOTE_COUNT - first_count, 8)?;
    base.chain_handle.mine_transactions(
        BlockHeight::from(SECOND_DEPOSIT_HEIGHT),
        vec![compact_transaction(&second, 0)?],
        sapling_trees_after(&[&first, &second])?,
    );
    base.chain_handle
        .advance_tip(BlockHeight::from(SECOND_DEPOSIT_HEIGHT + 20));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    let refused = sweep(&base, stale_approval, &submitter).await;
    let previewed = base.wallet.propose_shielded_sweep(&plan).await;
    for outcome in [refused.map(|_| ()), previewed.map(|_| ())] {
        assert!(
            matches!(
                &outcome,
                Err(WalletError::ProposalRejected {
                    kind: ProposalRejectionKind::ShieldedLimitExceeded {
                        limit: ShieldedBlockLimit::SaplingSpendsAndOutputs,
                        component_count,
                    },
                    ..
                }) if *component_count > OVERSIZED_NOTE_COUNT
            ),
            "no block could include the sweep, whatever was approved, and the preview after \
             the refusal finds every note unlocked: {outcome:?}"
        );
    }
    assert_nothing_recorded(&base, &submitter).await?;
    Ok(())
}

/// The mock scans real ciphertexts and never submits this synthetic deposit.
fn sapling_deposit(
    base: &ChainWallet,
    note_count: usize,
    rng_seed: u64,
) -> Result<Transaction, FixtureError> {
    let ufvk = zally_keys::derive_ufvk(base.network, &base.seed, zip32::AccountId::ZERO)
        .map_err(|_| FixtureError::Fixture("wallet viewing key"))?;
    let (_, wallet_address) = ufvk
        .sapling()
        .ok_or(FixtureError::Fixture("wallet has no Sapling key"))?
        .default_address();
    let mut builder = SaplingBuilder::new(
        Zip212Enforcement::On,
        SaplingBundleType::DEFAULT,
        sapling::Anchor::empty_tree(),
    );
    for _ in 0..note_count {
        let note_zat = sapling::value::NoteValue::from_raw(NOTE_FUNDING_ZAT);
        builder
            .add_output(None, wallet_address, note_zat, [0; 512])
            .map_err(|_| FixtureError::Fixture("Sapling output"))?;
    }
    let (bundle, _) = builder
        .build::<SpendParameters, OutputParameters, _, ZatBalance>(
            &[],
            StdRng::seed_from_u64(rng_seed),
        )
        .map_err(|_| FixtureError::Fixture("Sapling bundle"))?
        .ok_or(FixtureError::Fixture("empty Sapling bundle"))?;
    let bundle = bundle.map_authorization::<(), sapling::bundle::Authorized>(
        (),
        |(), _| [0; 192],
        |(), _| [0; 192],
        |(), _| [0; 64].into(),
        |(), _| sapling::bundle::Authorized {
            binding_sig: [0; 64].into(),
        },
    );
    let deposit = TransactionData::<Authorized>::from_parts_v6(
        BranchId::Nu7,
        0,
        UpstreamBlockHeight::from_u32(0),
        None,
        Some(bundle),
        None,
        None,
    )
    .freeze()?;
    Ok(deposit)
}

/// What a submitted Sapling-only transaction pays a recipient, read from its bytes.
struct SweptOutputs {
    /// Value and memo of each Sapling output the recipient's key decrypts.
    received: Vec<(u64, [u8; 512])>,
    fee_zat: u64,
}

impl SweptOutputs {
    fn read(raw: &[u8], ivk: &PreparedIncomingViewingKey) -> Result<Self, FixtureError> {
        let transaction = Transaction::read(raw, BranchId::Nu7)?;
        if transaction.transparent_bundle().is_some() || transaction.orchard_bundle().is_some() {
            return Err(FixtureError::Fixture(
                "a Sapling sweep to a Sapling address carries only a Sapling bundle",
            ));
        }
        let sapling_bundle = transaction
            .sapling_bundle()
            .ok_or(FixtureError::Fixture("no Sapling bundle"))?;
        let received = sapling_bundle
            .shielded_outputs()
            .iter()
            .filter_map(|output| try_sapling_note_decryption(ivk, output, Zip212Enforcement::On))
            .map(|(note, _, memo)| (note.value().inner(), memo))
            .collect();
        let fee_zat = u64::try_from(i64::from(*sapling_bundle.value_balance()))
            .map_err(|_| FixtureError::Fixture("outputs exceed the Sapling value spent"))?;
        Ok(Self { received, fee_zat })
    }
}

/// A Sapling address of another wallet, and the key that decrypts its outputs.
struct OutsideRecipient {
    address: PaymentRecipient,
    ivk: PreparedIncomingViewingKey,
}

impl OutsideRecipient {
    fn on(network: Network) -> Result<Self, FixtureError> {
        let seed = SeedMaterial::from_raw_bytes(vec![0x42; 32])
            .map_err(|_| FixtureError::Fixture("recipient seed"))?;
        let ufvk = zally_keys::derive_ufvk(network, &seed, zip32::AccountId::ZERO)
            .map_err(|_| FixtureError::Fixture("recipient viewing key"))?;
        let sapling_key = ufvk
            .sapling()
            .ok_or(FixtureError::Fixture("recipient has no Sapling key"))?;
        let (_, sapling_address) = sapling_key.default_address();
        Ok(Self {
            address: PaymentRecipient::SaplingAddress {
                encoded: zcash_keys::address::Address::from(sapling_address)
                    .encode(&network.to_parameters()),
                network,
            },
            ivk: PreparedIncomingViewingKey::new(&sapling_key.to_ivk(zip32::Scope::External)),
        })
    }

    /// A sweep of `base`'s Sapling pool to this recipient.
    fn sweep_of(&self, base: &ChainWallet) -> ShieldedSweepPlan {
        ShieldedSweepPlan::new(base.account_id, ShieldedPool::Sapling, self.address.clone())
    }
}

async fn sweep(
    base: &ChainWallet,
    approved: ShieldedSweepQuote,
    submitter: &MockSubmitter,
) -> Result<SendOutcome, WalletError> {
    let key = IdempotencyKey::try_from(SWEEP_KEY).map_err(|_| {
        WalletError::PaymentRequestParseFailed {
            reason: "idempotency key".into(),
        }
    })?;
    base.wallet
        .send_shielded_sweep(SendShieldedSweepPlan::new(approved, key, submitter))
        .await
}

async fn assert_nothing_recorded(
    base: &ChainWallet,
    submitter: &MockSubmitter,
) -> Result<(), FixtureError> {
    assert_eq!(submitter.handle().submission_count(), 0);
    assert_eq!(
        base.storage
            .find_idempotent_submission(&sweep_key()?)
            .await?,
        None,
        "a refused sweep binds no key"
    );
    Ok(())
}

fn submitted_tx_ids(submitter: &MockSubmitter) -> Vec<TxId> {
    submitter
        .handle()
        .submitted_bytes()
        .iter()
        .map(|raw| parsed_transaction_id(raw))
        .collect()
}

fn sweep_memo() -> Result<Memo, FixtureError> {
    Memo::from_bytes(SWEEP_MEMO).map_err(|_| FixtureError::Fixture("memo"))
}

fn sweep_key() -> Result<IdempotencyKey, FixtureError> {
    idempotency_key(SWEEP_KEY)
}

fn idempotency_key(key: &str) -> Result<IdempotencyKey, FixtureError> {
    IdempotencyKey::try_from(key).map_err(|_| FixtureError::Fixture("idempotency key"))
}

fn zatoshis(zat: u64) -> Result<Zatoshis, FixtureError> {
    Zatoshis::try_from(zat).map_err(|_| FixtureError::Fixture("zatoshi value out of range"))
}
