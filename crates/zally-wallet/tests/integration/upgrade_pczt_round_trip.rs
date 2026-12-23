//! A PCZT created at an NU7 or NU8 target height round-trips through Zally's PCZT roles and
//! extracts to a version 6 transaction on that upgrade's consensus branch, with its default
//! expiry.
//!
//! The wallet runs on the [`ironwood_note_fixtures`](super::ironwood_note_fixtures) chain and
//! creates (storage `create_pczt`), proves (`Prover`), signs (`Signer`), and extracts (storage
//! `extract_and_store_pczt`, the wallet's extraction path) a payment PCZT spending its note.
//!
//! When the next upgrade activates after the PCZT is created, the PCZT stays bound to the
//! earlier branch. The wallet refuses it once the upgrade's first block is next, and releases
//! the note it held.

use super::fixtures::CountingSealing;
use tempfile::TempDir;
use zally_chain::{SubmitterError, UnmineableReason};
use zally_core::{BlockHeight, IdempotencyKey, PaymentRecipient, TxId};
use zally_keys::{SeedMaterial, SeedSealing as _};
use zally_pczt::{Combiner, PcztBytes, Prover, Redactor, Signer};
use zally_storage::{ProposalPaymentRequest, ProposalRejectionKind, ScanRequest, WalletStorage};
use zally_testkit::{InMemorySealing, MockChainSource, MockSubmitter};
use zally_wallet::{
    ExportPaymentDisclosurePlan, ProposalPlan, RetryPolicy, SendPaymentPlan, Wallet, WalletError,
};
use zcash_payment_disclosure::{PaymentDisclosureProfile, verify_disclosure};
use zcash_primitives::transaction::builder::default_tx_expiry_delta;
use zcash_primitives::transaction::{Transaction, TxVersion};
use zcash_protocol::consensus::BranchId;

use super::ironwood_note_fixtures::{
    IronwoodNoteWallet, PAYMENT_ZAT, PCZT_CHAIN_TIP_HEIGHT, TestError, UpgradeCrossing, block,
    empty_tree_state, foreign_sapling_address, nu7_transaction_id, open_storage, open_wallet,
    regtest_with_nu7_at, regtest_with_nu8_at, scan_empty_chain, scan_ironwood_note,
    shield_into_ironwood, wallet_with_ironwood_note, zatoshis,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pczt_at_nu7_round_trips_through_prover_signer_and_extractor() -> Result<(), TestError> {
    pczt_round_trips(regtest_with_nu7_at(1), BranchId::Nu7).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pczt_at_nu8_round_trips_through_prover_signer_and_extractor() -> Result<(), TestError> {
    pczt_round_trips(regtest_with_nu8_at(1), BranchId::Nu8).await
}

async fn pczt_round_trips(
    network: zally_core::Network,
    branch_id: BranchId,
) -> Result<(), TestError> {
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

    let transaction = Transaction::read(extracted.raw_bytes.as_slice(), branch_id)?;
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
            branch_id
        )?)?,
        fee_zat
    );
    let target_height = PCZT_CHAIN_TIP_HEIGHT + 1;
    assert_eq!(transaction.version(), TxVersion::V6);
    assert_eq!(transaction.consensus_branch_id(), branch_id);
    assert!(transaction.ironwood_bundle().is_some());
    assert_eq!(
        u32::from(transaction.expiry_height()),
        target_height + default_tx_expiry_delta(branch_id)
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
        IdempotencyKey::try_from("pczt-target-expiry-0001")
            .map_err(|err| TestError::fixture(err.to_string()))?,
        recipient.clone(),
        zatoshis(PAYMENT_ZAT)?,
        submitter,
    )
    .with_target_expiry_height(target_expiry_height))
}

/// Activation height of the later upgrade, just after the PCZT is created.
const LATE_ACTIVATION_HEIGHT: u32 = PCZT_CHAIN_TIP_HEIGHT + 3;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pczt_created_before_nu7_is_refused_once_nu7_is_next_and_releases_its_note()
-> Result<(), TestError> {
    crossing_refuses_the_pczt_and_releases_its_note(UpgradeCrossing::Nu6_3ToNu7).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pczt_created_before_nu8_is_refused_once_nu8_is_next_and_releases_its_note()
-> Result<(), TestError> {
    crossing_refuses_the_pczt_and_releases_its_note(UpgradeCrossing::Nu7ToNu8).await
}

async fn crossing_refuses_the_pczt_and_releases_its_note(
    crossing: UpgradeCrossing,
) -> Result<(), TestError> {
    let network = crossing.network(LATE_ACTIVATION_HEIGHT);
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

    // Created, proved, and signed while the next block is still on the earlier branch.
    let created = wallet.propose_pczt(payment.clone(), None).await?;
    assert_eq!(
        *created.parse()?.global().consensus_branch_id(),
        u32::from(crossing.branch_before())
    );
    let signed = wallet
        .sign_pczt(&wallet.prove_pczt(&created).await?)
        .await?;
    assert!(
        wallet.propose_pczt(payment.clone(), None).await.is_err(),
        "the PCZT holds the wallet's only note"
    );

    // The next block is the first one of the later upgrade.
    let stale_tip = LATE_ACTIVATION_HEIGHT - 1;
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

    let crossed = Some(crossed_branch(crossing));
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
        u32::from(crossing.branch_after()),
        "the released note funds a PCZT for the later branch"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_sent_at_nu8_can_be_disclosed_and_verified() -> Result<(), TestError> {
    let network = regtest_with_nu8_at(1);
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
    let created = wallet
        .propose_pczt(
            ProposalPlan::conventional(account_id, recipient.clone(), zatoshis(PAYMENT_ZAT)?, None),
            None,
        )
        .await?;
    let signed = wallet
        .sign_pczt(&wallet.prove_pczt(&created).await?)
        .await?;
    let extracted = storage.extract_and_store_pczt(signed.into_bytes()).await?;

    let disclosure = wallet
        .export_payment_disclosure(ExportPaymentDisclosurePlan::new(
            extracted.tx_id,
            recipient,
            zatoshis(PAYMENT_ZAT)?,
            b"nu8-disclosure".to_vec(),
            PaymentDisclosureProfile::ZallyIronwood,
        ))
        .await?;
    let (spend_bytes, output_bytes) = wagyu_zcash_parameters::load_sapling_parameters();
    let (spend_verifying_key, _) =
        zcash_proofs::prover::LocalTxProver::from_bytes(&spend_bytes, &output_bytes)
            .verifying_keys();
    let evidence = verify_disclosure(
        disclosure.portable(),
        &extracted.raw_bytes,
        (PCZT_CHAIN_TIP_HEIGHT + 1).into(),
        &network.to_parameters(),
        &spend_verifying_key.prepare(),
    )
    .map_err(|err| TestError::fixture(err.to_string()))?;
    assert_eq!(
        evidence.transaction_id().as_ref(),
        extracted.tx_id.as_bytes()
    );
    assert_eq!(
        evidence
            .ironwood_outputs()
            .iter()
            .map(zcash_payment_disclosure::IronwoodOutputEvidence::amount_zat)
            .collect::<Vec<_>>(),
        [PAYMENT_ZAT]
    );
    Ok(())
}

/// An Ironwood note cannot fund a Sapling payment once ZIP 219 closes the Sapling pool to new
/// value, so the preview, the PCZT, and the send all refuse it with the same kind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sapling_deposit_is_refused_by_the_preview_the_pczt_and_the_send() -> Result<(), TestError>
{
    let network = regtest_with_nu8_at(1);
    let temp = TempDir::new()?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    let (wallet, storage, account_id) = spending_wallet(network, &temp, &seed).await?;
    let recipient = PaymentRecipient::SaplingAddress {
        encoded: foreign_sapling_address(network)
            .ok_or_else(|| TestError::fixture("Sapling recipient"))?,
        network,
    };
    let payment =
        ProposalPlan::conventional(account_id, recipient.clone(), zatoshis(PAYMENT_ZAT)?, None);
    let submitter = MockSubmitter::accepting(network);
    let idempotency_key = IdempotencyKey::try_from("sapling-deposit-0001")
        .map_err(|_| TestError::fixture("idempotency key"))?;

    let unlocked_zat = storage.get_account_balance(account_id).await?.ironwood_zat;
    let previewed = wallet.propose(payment.clone()).await.map(|_| ());
    let proposed = wallet.propose_pczt(payment, None).await.map(|_| ());
    let sent = wallet
        .send_payment(SendPaymentPlan::conventional(
            account_id,
            idempotency_key.clone(),
            recipient,
            zatoshis(PAYMENT_ZAT)?,
            &submitter,
        ))
        .await
        .map(|_| ());
    for outcome in [previewed, proposed, sent] {
        assert!(
            matches!(
                &outcome,
                Err(WalletError::ProposalRejected {
                    kind: ProposalRejectionKind::SaplingDepositForbidden,
                    ..
                })
            ),
            "{outcome:?}"
        );
    }
    assert_eq!(submitter.handle().submission_count(), 0);
    assert_eq!(
        storage.find_idempotent_submission(&idempotency_key).await?,
        None
    );
    assert_eq!(
        storage.get_account_balance(account_id).await?.ironwood_zat,
        unlocked_zat,
        "a refused payment leaves the note unlocked"
    );
    Ok(())
}

/// Unified address with the Bonsai post-quantum receiver of a fixed commitment, and with the
/// Orchard receiver `orchard` if given.
fn post_quantum_recipient(
    network: zally_core::Network,
    orchard: Option<orchard::Address>,
) -> PaymentRecipient {
    use zcash_address::unified::{PqP2shReceiver, PqScheme};

    let address = zcash_keys::address::UnifiedAddress::from_pq_p2sh_receiver(
        orchard,
        PqP2shReceiver::from_parts(PqScheme::BONSAI, [0x5a; 32]),
        None,
        None,
    );
    PaymentRecipient::UnifiedAddress {
        encoded: address.encode(&network.to_parameters()),
        network,
    }
}

/// librustzcash would pay the address with a version 7 transaction from NU8, and refuses it
/// before NU8. Zally refuses it the same way at both heights, on every path that pays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recipient_with_only_a_post_quantum_receiver_is_refused_on_every_path()
-> Result<(), TestError> {
    for network in [regtest_with_nu7_at(1), regtest_with_nu8_at(1)] {
        let temp = TempDir::new()?;
        let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
            .map_err(|err| TestError::fixture(err.to_string()))?;
        let (wallet, storage, account_id) = spending_wallet(network, &temp, &seed).await?;
        let unlocked_zat = storage.get_account_balance(account_id).await?.ironwood_zat;
        let submitter = MockSubmitter::accepting(network);
        let key = IdempotencyKey::try_from("post-quantum-0001")
            .map_err(|_| TestError::fixture("idempotency key"))?;
        let recipient = post_quantum_recipient(network, None);

        let single = single_payment_outcomes(&wallet, account_id, &recipient, &key, &submitter);
        let mut outcomes = single.await?;
        outcomes.extend(
            batch_and_sweep_outcomes(&wallet, account_id, &recipient, &key, &submitter).await?,
        );
        for (path, outcome) in outcomes {
            assert!(
                matches!(
                    outcome,
                    Err(WalletError::ProposalRejected {
                        kind: ProposalRejectionKind::RecipientAddressUnsupported,
                        ..
                    })
                ),
                "{path}: {outcome:?}"
            );
        }
        assert_eq!(submitter.handle().submission_count(), 0);
        assert_eq!(storage.find_idempotent_submission(&key).await?, None);
        assert_eq!(
            storage.get_account_balance(account_id).await?.ironwood_zat,
            unlocked_zat,
            "a refused payment leaves the note unlocked"
        );
    }
    Ok(())
}

type PathOutcome = (&'static str, Result<(), WalletError>);

async fn single_payment_outcomes(
    wallet: &Wallet,
    account_id: zally_core::AccountId,
    recipient: &PaymentRecipient,
    key: &IdempotencyKey,
    submitter: &MockSubmitter,
) -> Result<Vec<PathOutcome>, TestError> {
    let payment =
        ProposalPlan::conventional(account_id, recipient.clone(), zatoshis(PAYMENT_ZAT)?, None);
    let sent = wallet
        .send_payment(SendPaymentPlan::conventional(
            account_id,
            key.clone(),
            recipient.clone(),
            zatoshis(PAYMENT_ZAT)?,
            submitter,
        ))
        .await;
    Ok(vec![
        ("preview", wallet.propose(payment.clone()).await.map(|_| ())),
        ("PCZT", wallet.propose_pczt(payment, None).await.map(|_| ())),
        ("send", sent.map(|_| ())),
    ])
}

async fn batch_and_sweep_outcomes(
    wallet: &Wallet,
    account_id: zally_core::AccountId,
    recipient: &PaymentRecipient,
    key: &IdempotencyKey,
    submitter: &MockSubmitter,
) -> Result<Vec<PathOutcome>, TestError> {
    use zally_chain::ShieldedPool;
    use zally_wallet::{
        ParsedPayment, PaymentRequest, SendPaymentRequestPlan, SendShieldedSweepPlan,
        ShieldedSweepPlan, ShieldedSweepQuote,
    };

    let batch = PaymentRequest::from_payments(
        vec![ParsedPayment::new(
            recipient.clone(),
            zatoshis(PAYMENT_ZAT)?,
        )],
        recipient.network(),
    )?;
    let sweep = ShieldedSweepPlan::new(account_id, ShieldedPool::Ironwood, recipient.clone());
    let approved = ShieldedSweepQuote::new(sweep.clone(), zatoshis(PAYMENT_ZAT)?, zatoshis(1_000)?);
    let batch_previewed = wallet.propose_payment_request(account_id, &batch).await;
    let batch_sent = wallet
        .send_payment_request(SendPaymentRequestPlan::new(
            account_id,
            key.clone(),
            batch,
            submitter,
        ))
        .await;
    let sweep_sent = wallet
        .send_shielded_sweep(SendShieldedSweepPlan::new(approved, key.clone(), submitter))
        .await;
    Ok(vec![
        ("batch preview", batch_previewed.map(|_| ())),
        ("batch send", batch_sent.map(|_| ())),
        (
            "sweep preview",
            wallet.propose_shielded_sweep(&sweep).await.map(|_| ()),
        ),
        ("sweep send", sweep_sent.map(|_| ())),
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recipient_with_orchard_and_post_quantum_receivers_is_paid_in_ironwood()
-> Result<(), TestError> {
    let network = regtest_with_nu8_at(1);
    let temp = TempDir::new()?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    let (wallet, storage, account_id) = spending_wallet(network, &temp, &seed).await?;
    let orchard_receiver = *storage
        .derive_next_address(account_id)
        .await?
        .orchard()
        .ok_or_else(|| TestError::fixture("the address has an Orchard receiver"))?;
    let created = wallet
        .propose_pczt(
            ProposalPlan::conventional(
                account_id,
                post_quantum_recipient(network, Some(orchard_receiver)),
                zatoshis(PAYMENT_ZAT)?,
                None,
            ),
            None,
        )
        .await?;
    let signed = wallet
        .sign_pczt(&wallet.prove_pczt(&created).await?)
        .await?;
    let extracted = storage.extract_and_store_pczt(signed.into_bytes()).await?;
    let transaction = Transaction::read(extracted.raw_bytes.as_slice(), BranchId::Nu8)?;
    assert_eq!(transaction.version(), TxVersion::V6);
    assert!(transaction.transparent_bundle().is_none());
    assert!(transaction.ironwood_bundle().is_some());
    Ok(())
}

const fn crossed_branch(crossing: UpgradeCrossing) -> UnmineableReason {
    UnmineableReason::ConsensusBranchMismatch {
        signed_branch_id: crossing.branch_before(),
        next_branch_id: crossing.branch_after(),
    }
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
