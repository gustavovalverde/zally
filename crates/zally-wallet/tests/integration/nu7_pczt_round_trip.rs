//! A PCZT created at an NU7 target height round-trips through Zally's PCZT roles and extracts
//! to a version 6 transaction on the NU7 consensus branch with the NU7 default expiry.
//!
//! The wallet runs on the [`ironwood_note_fixtures`](super::ironwood_note_fixtures) chain and
//! creates (storage `create_pczt`), proves (`Prover`), signs (`Signer`), and extracts (storage
//! `extract_and_store_pczt`, the wallet's extraction path) a payment PCZT spending its note.
//!
//! On a chain where NU7 activates after the PCZT is created, the PCZT is bound to the NU6.3
//! branch, and the wallet refuses it once NU7 is the next block, releasing the note it held.

use super::fixtures::CountingSealing;
use tempfile::TempDir;
use zally_chain::{SubmitterError, UnmineableReason};
use zally_core::{BlockHeight, PaymentRecipient, TxId};
use zally_keys::{SeedMaterial, SeedSealing as _};
use zally_pczt::{Combiner, PcztBytes, Prover, Redactor, Signer};
use zally_storage::{ProposalPaymentRequest, ScanRequest, WalletStorage};
use zally_testkit::{InMemorySealing, MockChainSource, MockSubmitter};
use zally_wallet::{ProposalPlan, RetryPolicy, Wallet, WalletError};
use zcash_primitives::transaction::builder::default_tx_expiry_delta;
use zcash_primitives::transaction::{Transaction, TxVersion};
use zcash_protocol::consensus::BranchId;

use super::ironwood_note_fixtures::{
    IronwoodNoteWallet, PAYMENT_ZAT, PCZT_CHAIN_TIP_HEIGHT, TestError, block, empty_tree_state,
    nu7_transaction_id, open_storage, open_wallet, regtest_with_nu7_at, scan_empty_chain,
    scan_ironwood_note, shield_into_ironwood, wallet_with_ironwood_note, zatoshis,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pczt_at_nu7_round_trips_through_prover_signer_and_extractor() -> Result<(), TestError> {
    let network = regtest_with_nu7_at(1);
    let temp = TempDir::new()?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    let IronwoodNoteWallet {
        storage,
        account_id,
        ..
    } = wallet_with_ironwood_note(network, &temp, &seed).await?;

    let recipient = storage
        .derive_next_address(account_id)
        .await?
        .encode(&network.to_parameters());
    let created = storage
        .create_pczt(
            ProposalPaymentRequest::new(account_id, recipient, zatoshis(PAYMENT_ZAT)?, None),
            None,
        )
        .await?;
    let proved = Prover::new(network)
        .prove_with_seed(PcztBytes::from_serialized(created, network), &seed)
        .await?;
    let signed = Signer::new(network).sign_with_seed(proved, &seed).await?;
    for parameter_name in [
        zcash_proofs::SAPLING_SPEND_NAME,
        zcash_proofs::SAPLING_OUTPUT_NAME,
    ] {
        std::fs::remove_file(temp.path().join(parameter_name))?;
    }
    let extracted_by_role = zally_pczt::Extractor::new().extract(signed.clone())?;
    let extracted = storage.extract_and_store_pczt(signed.into_bytes()).await?;

    let transaction = Transaction::read(extracted.raw_bytes.as_slice(), BranchId::Nu7)?;
    assert!(transaction.sapling_bundle().is_none());
    assert_eq!(
        extracted_by_role.tx_id, extracted.tx_id,
        "both extraction paths commit to the authorized effects"
    );
    let fee_zat = transaction_fee_zat(&transaction)?;
    assert_eq!(
        extracted.fee_zat.map(zally_core::Zatoshis::as_u64),
        Some(fee_zat),
        "extraction reports the fee the transaction pays"
    );
    assert_eq!(
        transaction_fee_zat(&Transaction::read(
            extracted_by_role.raw_bytes.as_slice(),
            BranchId::Nu7
        )?)?,
        fee_zat
    );
    let target_height = PCZT_CHAIN_TIP_HEIGHT + 1;
    assert_eq!(transaction.version(), TxVersion::V6);
    assert_eq!(transaction.consensus_branch_id(), BranchId::Nu7);
    assert_eq!(u32::from(transaction.consensus_branch_id()), 0x7719_0AD9);
    assert!(transaction.ironwood_bundle().is_some());
    assert_eq!(
        u32::from(transaction.expiry_height()),
        target_height + default_tx_expiry_delta(BranchId::Nu7)
    );
    Ok(())
}

/// Fee a transaction that spends no transparent output pays.
fn transaction_fee_zat(transaction: &Transaction) -> Result<u64, TestError> {
    super::reorg_fixtures::paid_fee_zat(transaction, |_| None)
        .map_err(|err| TestError::fixture(err.to_string()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_with_a_target_expiry_reports_its_fee_when_sent_and_retried()
-> Result<(), TestError> {
    let network = regtest_with_nu7_at(1);
    let temp = TempDir::new()?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    let (wallet, storage, account_id) = spending_wallet(network, &temp, &seed).await?;
    let recipient = PaymentRecipient::UnifiedAddress {
        encoded: storage
            .derive_next_address(account_id)
            .await?
            .encode(&network.to_parameters()),
        network,
    };
    let target_expiry_height = BlockHeight::from(PCZT_CHAIN_TIP_HEIGHT + TARGET_EXPIRY_BLOCKS);
    let submitter = MockSubmitter::accepting(network).with_tx_id_derivation(nu7_transaction_id);

    let sent = wallet
        .send_payment(target_expiry_payment(
            account_id,
            &recipient,
            target_expiry_height,
            &submitter,
        )?)
        .await?;
    assert_eq!(sent.signed.tx_expiry_height, target_expiry_height);
    let [paying_raw] = submitter
        .handle()
        .submitted_bytes()
        .try_into()
        .map_err(|_| TestError::fixture("the payment submits one transaction"))?;
    let fee_zat = transaction_fee_zat(&Transaction::read(paying_raw.as_slice(), BranchId::Nu7)?)?;
    assert!(fee_zat > 0);
    assert_eq!(sent.signed.fee_zat.as_u64(), fee_zat);

    let retried = wallet
        .send_payment(target_expiry_payment(
            account_id,
            &recipient,
            target_expiry_height,
            &submitter,
        )?)
        .await?;
    assert_eq!(retried.tx_id(), sent.tx_id());
    assert_eq!(
        submitter.handle().submission_count(),
        2,
        "a retry submits the bound transaction again"
    );
    assert_eq!(
        retried.signed.fee_zat.as_u64(),
        fee_zat,
        "a retry reports the fee the wallet recorded when it extracted the transaction"
    );
    Ok(())
}

/// Blocks above the wallet's tip where a payment's target expiry lands.
const TARGET_EXPIRY_BLOCKS: u32 = 20;

/// A wallet that owns one spendable Ironwood note, with its storage handle and account.
async fn spending_wallet(
    network: zally_core::Network,
    temp: &TempDir,
    seed: &SeedMaterial,
) -> Result<(Wallet, zally_storage::Sqlite, zally_core::AccountId), TestError> {
    let IronwoodNoteWallet {
        storage,
        account_id,
        ..
    } = wallet_with_ironwood_note(network, temp, seed).await?;
    let tip = BlockHeight::from(PCZT_CHAIN_TIP_HEIGHT);
    storage.record_chain_tips(tip, tip).await?;
    let sealing = InMemorySealing::new();
    sealing.seal_seed(seed).await?;
    let (wallet, _) = Wallet::builder(network, sealing, storage.clone())
        .open()
        .await?;
    wallet.set_retry_policy(RetryPolicy::none());
    Ok((wallet, storage, account_id))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_a_pczt_holds_stays_out_of_an_ironwood_sweep() -> Result<(), TestError> {
    use zally_chain::ShieldedPool;
    use zally_core::IdempotencyKey;
    use zally_wallet::{SendShieldedSweepPlan, ShieldedSweepPlan};

    let network = regtest_with_nu7_at(1);
    let temp = TempDir::new()?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    let (wallet, storage, account_id) = spending_wallet(network, &temp, &seed).await?;
    let recipient = PaymentRecipient::UnifiedAddress {
        encoded: storage
            .derive_next_address(account_id)
            .await?
            .encode(&network.to_parameters()),
        network,
    };
    let sweep = ShieldedSweepPlan::new(account_id, ShieldedPool::Ironwood, recipient.clone());
    let quote = wallet.propose_shielded_sweep(&sweep).await?;
    let pczt = wallet
        .propose_pczt(
            ProposalPlan::conventional(account_id, recipient, zatoshis(PAYMENT_ZAT)?, None),
            None,
        )
        .await?;
    let submitter = MockSubmitter::accepting(network);
    let key = IdempotencyKey::try_from("ironwood-sweep-0001")
        .map_err(|_| TestError::fixture("idempotency key"))?;

    let previewed = wallet.propose_shielded_sweep(&sweep).await;
    let refused = wallet
        .send_shielded_sweep(SendShieldedSweepPlan::new(
            quote.clone(),
            key.clone(),
            &submitter,
        ))
        .await;
    for outcome in [previewed.map(|_| ()), refused.map(|_| ())] {
        assert!(
            matches!(&outcome, Err(WalletError::InsufficientBalance { .. })),
            "the PCZT's note is not swept: {outcome:?}"
        );
    }
    assert_eq!(submitter.handle().submission_count(), 0);
    assert_eq!(storage.find_idempotent_submission(&key).await?, None);

    wallet.abandon_pczt(&pczt).await?;
    assert_eq!(
        wallet.propose_shielded_sweep(&sweep).await?,
        quote,
        "abandoning the PCZT returns its note to the sweep"
    );
    Ok(())
}

fn target_expiry_payment<'a>(
    account_id: zally_core::AccountId,
    recipient: &PaymentRecipient,
    target_expiry_height: BlockHeight,
    submitter: &'a MockSubmitter,
) -> Result<zally_wallet::SendPaymentPlan<'a>, TestError> {
    Ok(zally_wallet::SendPaymentPlan::conventional(
        account_id,
        zally_core::IdempotencyKey::try_from("pczt-target-expiry-0001")
            .map_err(|err| TestError::fixture(err.to_string()))?,
        recipient.clone(),
        zatoshis(PAYMENT_ZAT)?,
        submitter,
    )
    .with_target_expiry_height(target_expiry_height))
}

/// NU7 activation height for the chain on which a PCZT is created just before NU7.
const LATE_NU7_ACTIVATION_HEIGHT: u32 = PCZT_CHAIN_TIP_HEIGHT + 3;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pczt_created_before_nu7_is_refused_once_nu7_is_next_and_releases_its_note()
-> Result<(), TestError> {
    let network = regtest_with_nu7_at(LATE_NU7_ACTIVATION_HEIGHT);
    let temp = TempDir::new()?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    let IronwoodNoteWallet {
        storage,
        account_id,
        tip_tree_state,
        ironwood_tree_size,
    } = wallet_with_ironwood_note(network, &temp, &seed).await?;
    let tip = BlockHeight::from(PCZT_CHAIN_TIP_HEIGHT);
    storage.record_chain_tips(tip, tip).await?;
    let sealing = InMemorySealing::new();
    sealing.seal_seed(&seed).await?;
    let (wallet, _) = Wallet::builder(network, sealing, storage.clone())
        .open()
        .await?;
    let payment = ProposalPlan::conventional(
        account_id,
        PaymentRecipient::UnifiedAddress {
            encoded: storage
                .derive_next_address(account_id)
                .await?
                .encode(&network.to_parameters()),
            network,
        },
        zatoshis(PAYMENT_ZAT)?,
        None,
    );

    // Created, proved, and signed while the next block is still an NU6.3 block.
    let created = wallet.propose_pczt(payment.clone(), None).await?;
    assert_eq!(
        *created.parse()?.global().consensus_branch_id(),
        u32::from(BranchId::Nu6_3)
    );
    let signed = wallet
        .sign_pczt(&wallet.prove_pczt(&created).await?)
        .await?;
    assert!(
        wallet.propose_pczt(payment.clone(), None).await.is_err(),
        "the PCZT holds the wallet's only note"
    );

    // The chain reaches the last NU6.3 block, so the next block is an NU7 block.
    let stale_tip = LATE_NU7_ACTIVATION_HEIGHT - 1;
    storage
        .update_chain_tip(BlockHeight::from(stale_tip))
        .await?;
    storage
        .scan_blocks(ScanRequest::new(
            (PCZT_CHAIN_TIP_HEIGHT + 1..=stale_tip)
                .map(|height| block(height, Vec::new(), ironwood_tree_size))
                .collect(),
            BlockHeight::from(PCZT_CHAIN_TIP_HEIGHT + 1),
            tip_tree_state,
        ))
        .await?;
    let stale_tip = BlockHeight::from(stale_tip);
    storage.record_chain_tips(stale_tip, stale_tip).await?;

    let crossed = Some(UnmineableReason::ConsensusBranchMismatch {
        signed_branch_id: BranchId::Nu6_3,
        next_branch_id: BranchId::Nu7,
    });
    assert_eq!(
        unmineable_reason(&wallet.extract_pczt(&signed).await),
        crossed,
        "extraction refuses the stale PCZT before storing its transaction"
    );
    assert_eq!(
        unmineable_reason(&wallet.prove_pczt(&created).await),
        crossed
    );
    assert_eq!(
        unmineable_reason(&wallet.sign_pczt(&created).await),
        crossed
    );

    let recreated = wallet.propose_pczt(payment, None).await?;
    assert_eq!(
        *recreated.parse()?.global().consensus_branch_id(),
        u32::from(BranchId::Nu7),
        "the released note funds a PCZT for the NU7 branch"
    );
    Ok(())
}

fn unmineable_reason<T>(outcome: &Result<T, WalletError>) -> Option<UnmineableReason> {
    match outcome {
        Err(WalletError::TransactionUnmineable { reason }) => Some(*reason),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pczt_submission_retried_after_a_lost_acknowledgement_submits_the_same_transaction()
-> Result<(), TestError> {
    let network = regtest_with_nu7_at(1);
    let temp = TempDir::new()?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    let (wallet, storage, account_id) = spending_wallet(network, &temp, &seed).await?;
    let payment = ProposalPlan::conventional(
        account_id,
        PaymentRecipient::UnifiedAddress {
            encoded: storage
                .derive_next_address(account_id)
                .await?
                .encode(&network.to_parameters()),
            network,
        },
        zatoshis(PAYMENT_ZAT)?,
        None,
    );
    let created = wallet.propose_pczt(payment, None).await?;
    let signed = wallet
        .sign_pczt(&wallet.prove_pczt(&created).await?)
        .await?;
    let submitter = MockSubmitter::accepting(network).with_tx_id_derivation(nu7_transaction_id);
    let submissions = submitter.handle();
    submissions.fail_submit_next(1, || SubmitterError::Unavailable {
        reason: "acknowledgement lost".to_owned(),
    });

    let first = wallet.extract_and_submit_pczt(&signed, &submitter).await;
    assert!(
        matches!(&first, Err(error) if error.is_retryable()),
        "the lost acknowledgement surfaces as a retryable error: {first:?}"
    );
    let retried = wallet.extract_and_submit_pczt(&signed, &submitter).await?;
    let received = submissions.submitted_bytes();
    assert_eq!(received.len(), 1);
    assert_eq!(
        received.first().map(|raw| nu7_transaction_id(raw)),
        Some(retried.tx_id()),
        "the retry submits the transaction the PCZT already extracted"
    );
    assert_eq!(wallet.extract_pczt(&signed).await?, retried.tx_id());
    let paying_raw = received
        .first()
        .ok_or_else(|| TestError::fixture("the retry submitted the transaction"))?;
    assert_eq!(
        retried.signed.fee_zat.as_u64(),
        transaction_fee_zat(&Transaction::read(paying_raw.as_slice(), BranchId::Nu7)?)?,
        "the outcome reports the fee the transaction pays"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ufvk_wallet_proves_and_submits_a_pczt_signed_on_a_remote_copy() -> Result<(), TestError>
{
    let network = regtest_with_nu7_at(1);
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    let seeded_temp = TempDir::new()?;
    let (seeded, account_id) = open_wallet(network, &seeded_temp, &seed).await?;
    let shielding = shield_into_ironwood(&seeded, account_id, &seed).await?;
    let ufvk = seeded.get_account_ufvk(account_id).await?;

    let replica_temp = TempDir::new()?;
    let storage = open_storage(network, &replica_temp).await?;
    storage
        .create_account_for_ufvk(&ufvk, empty_tree_state(network, 0))
        .await?;
    scan_empty_chain(&storage, network).await?;
    scan_ironwood_note(&storage, network, &shielding).await?;
    let tip = BlockHeight::from(PCZT_CHAIN_TIP_HEIGHT);
    storage.record_chain_tips(tip, tip).await?;
    let (wallet, opened_id) = Wallet::ufvk_builder(network, ufvk, storage.clone())
        .open_or_create_account(&MockChainSource::new(network), BlockHeight::from(1))
        .await?;
    assert_eq!(opened_id, account_id);
    let payment = ProposalPlan::conventional(
        account_id,
        PaymentRecipient::UnifiedAddress {
            encoded: wallet
                .derive_next_address(account_id)
                .await?
                .encode(&network.to_parameters()),
            network,
        },
        zatoshis(PAYMENT_ZAT)?,
        None,
    );

    let created = wallet.propose_pczt(payment.clone(), None).await?;
    let refused = wallet.sign_pczt(&created).await;
    assert!(
        matches!(refused, Err(WalletError::SpendingKeyUnavailable { .. })),
        "{refused:?}"
    );
    assert!(
        wallet.propose_pczt(payment, None).await.is_err(),
        "a refused PCZT keeps holding the wallet's only note for the external signer"
    );

    let copy = Redactor::new(network).export_for_signer(&created)?;
    let response = Signer::new(network).sign_with_seed(copy, &seed).await?;
    let signed = Combiner::new().combine(vec![created, response])?;
    let proven = wallet.prove_pczt(&signed).await?;
    let submitter = MockSubmitter::accepting(network).with_tx_id_derivation(nu7_transaction_id);
    let outcome = wallet.extract_and_submit_pczt(&proven, &submitter).await?;
    assert_eq!(
        submitter
            .handle()
            .submitted_bytes()
            .first()
            .map(|raw| nu7_transaction_id(raw)),
        Some(outcome.tx_id())
    );
    assert!(
        wallet
            .list_unspent_shielded_notes(account_id)
            .await?
            .iter()
            .all(|note| note.tx_id != TxId::from_bytes(*shielding.txid().as_ref())),
        "the seed-free wallet records its own spend of the note"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wallet_proves_an_ironwood_pczt_without_unsealing_its_seed() -> Result<(), TestError> {
    let network = regtest_with_nu7_at(1);
    let temp = TempDir::new()?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    let IronwoodNoteWallet {
        storage,
        account_id,
        ..
    } = wallet_with_ironwood_note(network, &temp, &seed).await?;
    let tip = BlockHeight::from(PCZT_CHAIN_TIP_HEIGHT);
    storage.record_chain_tips(tip, tip).await?;
    let sealing = CountingSealing::new();
    sealing.seal_seed(&seed).await?;
    let (wallet, _) = Wallet::builder(network, sealing.clone(), storage.clone())
        .open()
        .await?;
    sealing.refuse_unsealing();
    let unseal_attempts_after_open = sealing.unseal_attempt_count();
    let payment = ProposalPlan::conventional(
        account_id,
        PaymentRecipient::UnifiedAddress {
            encoded: storage
                .derive_next_address(account_id)
                .await?
                .encode(&network.to_parameters()),
            network,
        },
        zatoshis(PAYMENT_ZAT)?,
        None,
    );

    let created = wallet.propose_pczt(payment, None).await?;
    let proved = wallet.prove_pczt(&created).await?;
    assert_eq!(
        sealing.unseal_attempt_count(),
        unseal_attempts_after_open,
        "proving an Ironwood PCZT never asks for the seed"
    );
    assert!(
        matches!(
            Prover::new(network).prove(proved.clone()).await,
            Ok(reproved) if reproved == proved
        ),
        "a proven PCZT needs no further proofs"
    );

    let signed = Signer::new(network).sign_with_seed(proved, &seed).await?;
    let tx_id = wallet.extract_pczt(&signed).await?;
    let extracted = storage.extract_and_store_pczt(signed.into_bytes()).await?;
    assert_eq!(extracted.tx_id, tx_id);
    let transaction = Transaction::read(extracted.raw_bytes.as_slice(), BranchId::Nu7)?;
    assert!(transaction.ironwood_bundle().is_some());
    assert_eq!(
        sealing.unseal_attempt_count(),
        unseal_attempts_after_open,
        "extraction never asks for the seed"
    );
    Ok(())
}
