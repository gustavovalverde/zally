//! A rebuilt wallet keeps the inputs of a PCZT it extracted reserved until a block mines the
//! transaction or no block can include it.
//!
//! Extraction stores the transaction, and that record keeps the note it spends out of later
//! proposals. A rebuild from the birthday discards the record, and no idempotency key names a
//! PCZT's transaction, so the rescan would otherwise find the note unspent while the
//! transaction can still be mined, and the next proposal would spend it again.
//!
//! Keeping the note reserved never broadcasts anything: the rebuilt wallet does not submit a
//! transaction extracted without submission, and does not submit again one it submitted.
//! Abandoning a copy of the extracted PCZT leaves the reservation in place. Once a block mines
//! the transaction, the wallet's own scan records the spend and credits the change once.
//!
//! Extracting a PCZT whose own reservation was already released, as when the wallet judged it
//! unmineable at a tip a reorg later replaced, reserves the notes its stored transaction spends.
//! A later PCZT that selected such a note holds it after a rebuild, and abandoning that PCZT
//! leaves the note reserved for the extracted transaction.
//!
//! The PCZT the wallet retains hashes to the transaction it extracted, which is how an upgrade
//! ties a PCZT an earlier release retained to the stored transaction whose inputs it reserves.

use std::sync::Arc;

use zally_core::{BlockHeight, PaymentRecipient, TxId, Zatoshis};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions};
use zally_pczt::{PcztBytes, PcztError};
use zally_storage::{Sqlite, SqliteOptions, StorageError, WalletStorage as _};
use zally_testkit::MockSubmitter;
use zally_wallet::{ProposalPlan, SyncDriverPhase, Wallet, WalletError};
use zcash_primitives::transaction::Transaction;
use zcash_primitives::transaction::txid::{TxIdDigester, to_txid};
use zcash_protocol::consensus::BranchId;
use zcash_transparent::address::TransparentAddress;

use super::reorg_fixtures::{
    ChainWallet, FixtureError, FundedChain, SAPLING_SPEND_TIP_HEIGHT, compact_transaction,
    fast_driver_options, sapling_trees_after, spendable_sapling_chain, start_driver, sync_to_tip,
    transaction_id_submitter, wait_for_driver,
};

const PAYMENT_ZAT: u64 = 50_000;
const RECIPIENT_HASH: [u8; 20] = [0x3c; 20];
/// Blocks the chain advances past the block that mines the payment.
const BLOCKS_AFTER_THE_PAYMENT: u32 = 10;
/// Blocks a later PCZT's expiry falls after the expiry of the PCZT proposed before it.
const LATER_EXPIRY_BLOCKS: u32 = 100;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_extraction_records_neither_the_pczt_nor_the_reservation_change()
-> Result<(), TestError> {
    let FundedChain { base, .. } = spendable_sapling_chain().await?;
    let payment = transparent_payment(&base)?;
    let (_, signed) = signed_pczt(&base, &payment).await?;
    let ledger = rusqlite::Connection::open(base.temp.db_path())?;
    ledger.execute_batch(
        "CREATE TRIGGER interrupt_extraction
            BEFORE UPDATE OF extracted_tx_id_bytes ON ext_zally_pending_pczt_inputs
            BEGIN SELECT RAISE(ABORT, 'interrupted extraction'); END;",
    )?;
    let refused = base.wallet.extract_pczt(&signed).await;
    assert!(
        matches!(refused, Err(WalletError::Storage(StorageError::SqliteFailed { ref reason, .. }))
            if reason.contains("interrupted extraction")),
        "the reservation update must reach the interruption"
    );
    assert_eq!(recorded_extraction_counts(&ledger)?, (0, 0));
    ledger.execute_batch("DROP TRIGGER interrupt_extraction")?;
    let tx_id = base.wallet.extract_pczt(&signed).await?;
    assert_eq!(retained_effects_tx_id(&base, tx_id).await?, tx_id);
    assert_eq!(recorded_extraction_counts(&ledger)?, (1, 1));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_extraction_after_abandonment_records_no_reservation()
-> Result<(), TestError> {
    let FundedChain { base, .. } = spendable_sapling_chain().await?;
    let payment = transparent_payment(&base)?;
    let (created, signed) = signed_pczt(&base, &payment).await?;
    base.wallet.abandon_pczt(&created).await?;
    let ledger = rusqlite::Connection::open(base.temp.db_path())?;
    ledger.execute_batch(
        "CREATE TRIGGER interrupt_extraction
            BEFORE INSERT ON ext_zally_pending_pczt_inputs
            BEGIN SELECT RAISE(ABORT, 'interrupted extraction'); END;",
    )?;
    let refused = base.wallet.extract_pczt(&signed).await;
    assert!(
        matches!(refused, Err(WalletError::Storage(StorageError::SqliteFailed { ref reason, .. }))
            if reason.contains("interrupted extraction")),
        "the extraction must reserve the note its transaction spends"
    );
    assert_eq!(recorded_extraction_counts(&ledger)?, (0, 0));
    ledger.execute_batch("DROP TRIGGER interrupt_extraction")?;
    let tx_id = base.wallet.extract_pczt(&signed).await?;
    assert_eq!(retained_effects_tx_id(&base, tx_id).await?, tx_id);
    assert_eq!(recorded_extraction_counts(&ledger)?, (1, 1));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuilt_wallet_keeps_an_extracted_pczts_note_until_no_block_can_include_it()
-> Result<(), TestError> {
    let FundedChain {
        base,
        shielding_tx_id,
        ..
    } = spendable_sapling_chain().await?;
    let payment = transparent_payment(&base)?;
    let (created, signed) = signed_pczt(&base, &payment).await?;
    let expiry_height = *created.parse()?.global().expiry_height();
    let tx_id = base.wallet.extract_pczt(&signed).await?;
    assert_eq!(
        retained_effects_tx_id(&base, tx_id).await?,
        tx_id,
        "the retained PCZT's effects hash to the extracted transaction"
    );
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "the extracted transaction spends the wallet's only note"
    );

    base.wallet.reset_to_birthday(base.chain.as_ref()).await?;
    let base = reopen(base).await?;
    rescan_finds_the_note(&base, shielding_tx_id).await?;
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "the rescan finds the note reserved while the extracted transaction can be mined"
    );
    base.wallet.abandon_pczt(&created).await?;
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "abandoning a copy of the extracted PCZT leaves the note reserved"
    );

    let submitter = Arc::new(transaction_id_submitter(base.network));
    drive_to_tip(&base, &submitter, SAPLING_SPEND_TIP_HEIGHT).await?;
    assert_eq!(
        submitter.handle().submission_count(),
        0,
        "the wallet never submits a transaction extracted without submission"
    );

    advance_to(&base, expiry_height - 1).await?;
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "the next block can still include the extracted transaction"
    );
    advance_to(&base, expiry_height).await?;
    assert!(
        !is_note_held(&base.wallet, &payment).await?,
        "the note is free once no block can include the extracted transaction"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuilt_wallet_keeps_the_note_of_a_pczt_extracted_after_its_abandonment()
-> Result<(), TestError> {
    let FundedChain {
        base,
        shielding_tx_id,
        ..
    } = spendable_sapling_chain().await?;
    let payment = transparent_payment(&base)?;
    let (created, signed) = signed_pczt(&base, &payment).await?;
    let expiry_height = *created.parse()?.global().expiry_height();
    base.wallet.abandon_pczt(&created).await?;
    assert!(
        !is_note_held(&base.wallet, &payment).await?,
        "abandoning the PCZT releases its note before extraction"
    );
    let tx_id = base.wallet.extract_pczt(&signed).await?;
    assert_eq!(retained_effects_tx_id(&base, tx_id).await?, tx_id);

    base.wallet.reset_to_birthday(base.chain.as_ref()).await?;
    let base = reopen(base).await?;
    rescan_finds_the_note(&base, shielding_tx_id).await?;
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "the rescan finds the note reserved while the extracted transaction can be mined"
    );
    assert_eq!(
        base.wallet.extract_pczt(&signed).await?,
        tx_id,
        "the reservation recovered from the spend identifies the signing account"
    );
    base.wallet.reset_to_birthday(base.chain.as_ref()).await?;
    rescan_finds_the_note(&base, shielding_tx_id).await?;
    assert_eq!(
        base.wallet.extract_pczt(&signed).await?,
        tx_id,
        "retrying extraction keeps the original signing account across a second rebuild"
    );
    let submitter = Arc::new(transaction_id_submitter(base.network));
    drive_to_tip(&base, &submitter, SAPLING_SPEND_TIP_HEIGHT).await?;
    assert_eq!(
        submitter.handle().submission_count(),
        0,
        "the wallet never submits a transaction extracted without submission"
    );

    advance_to(&base, expiry_height - 1).await?;
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "the next block can still include the extracted transaction"
    );
    advance_to(&base, expiry_height).await?;
    assert!(
        !is_note_held(&base.wallet, &payment).await?,
        "the note is free once no block can include the extracted transaction"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuilt_wallet_keeps_a_submitted_pczts_note_until_a_block_mines_it()
-> Result<(), TestError> {
    let funded = spendable_sapling_chain().await?;
    let base = &funded.base;
    let payment = transparent_payment(base)?;
    let (created, signed) = signed_pczt(base, &payment).await?;
    let expiry_height = *created.parse()?.global().expiry_height();
    let submitter = Arc::new(transaction_id_submitter(base.network));
    let outcome = base
        .wallet
        .extract_and_submit_pczt(&signed, submitter.as_ref())
        .await?;
    let payment_tx = submitted_transaction(&submitter)?;
    assert_eq!(
        TxId::from_bytes(*payment_tx.txid().as_ref()),
        outcome.tx_id()
    );

    base.wallet.reset_to_birthday(base.chain.as_ref()).await?;
    rescan_finds_the_note(base, funded.shielding_tx_id).await?;
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "the rescan finds the note reserved while the submitted transaction can be mined"
    );
    drive_to_tip(base, &submitter, SAPLING_SPEND_TIP_HEIGHT).await?;
    assert_eq!(
        submitter.handle().submission_count(),
        1,
        "the rebuilt wallet does not submit the transaction again"
    );

    let mined_height = SAPLING_SPEND_TIP_HEIGHT + 1;
    base.chain_handle.mine_transactions(
        BlockHeight::from(mined_height),
        vec![compact_transaction(&payment_tx, 1)?],
        sapling_trees_after(&[&funded.shielding, &payment_tx])?,
    );
    advance_to(base, mined_height + BLOCKS_AFTER_THE_PAYMENT).await?;
    assert_paid_once(base, funded.shielding_tx_id, outcome.tx_id()).await?;

    advance_to(base, expiry_height + 1).await?;
    base.wallet.reset_to_birthday(base.chain.as_ref()).await?;
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    assert_paid_once(base, funded.shielding_tx_id, outcome.tx_id()).await?;
    drive_to_tip(base, &submitter, expiry_height + 1).await?;
    assert_eq!(
        submitter.handle().submission_count(),
        1,
        "a mined transaction is never submitted again"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoning_a_later_pczt_keeps_the_note_an_earlier_extracted_pczt_spends()
-> Result<(), TestError> {
    let FundedChain {
        base,
        shielding_tx_id,
        ..
    } = spendable_sapling_chain().await?;
    let payment = transparent_payment(&base)?;
    let (earlier, signed) = signed_pczt(&base, &payment).await?;
    let expiry_height = *earlier.parse()?.global().expiry_height();
    base.wallet.abandon_pczt(&earlier).await?;
    let later = base
        .wallet
        .propose_pczt(
            payment.clone(),
            Some(BlockHeight::from(expiry_height + LATER_EXPIRY_BLOCKS)),
        )
        .await?;
    let tx_id = base.wallet.extract_pczt(&signed).await?;
    assert_eq!(retained_effects_tx_id(&base, tx_id).await?, tx_id);

    base.wallet.reset_to_birthday(base.chain.as_ref()).await?;
    let base = reopen(base).await?;
    rescan_finds_the_note(&base, shielding_tx_id).await?;
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "the rescan finds the note reserved while the extracted transaction can be mined"
    );
    base.wallet.abandon_pczt(&later).await?;
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "abandoning the later PCZT leaves the note reserved for the extracted transaction"
    );
    base.wallet.abandon_pczt(&later).await?;
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "abandoning the later PCZT again leaves the note reserved"
    );

    advance_to(&base, expiry_height - 1).await?;
    assert!(
        is_note_held(&base.wallet, &payment).await?,
        "the next block can still include the extracted transaction"
    );
    advance_to(&base, expiry_height).await?;
    assert!(
        !is_note_held(&base.wallet, &payment).await?,
        "the note is free once no block can include the extracted transaction, although the \
         abandoned PCZT would have expired later"
    );
    Ok(())
}

fn transparent_payment(base: &ChainWallet) -> Result<ProposalPlan, TestError> {
    let network = base.network;
    let encoded = zcash_keys::address::Address::Transparent(TransparentAddress::PublicKeyHash(
        RECIPIENT_HASH,
    ))
    .encode(&network.to_parameters());
    Ok(ProposalPlan::conventional(
        base.account_id,
        PaymentRecipient::TransparentAddress { encoded, network },
        Zatoshis::try_from(PAYMENT_ZAT).map_err(|_| TestError::Fixture("payment amount"))?,
        None,
    ))
}

/// Proposes `payment` as a PCZT and proves and signs it; returns the created and signed PCZTs.
async fn signed_pczt(
    base: &ChainWallet,
    payment: &ProposalPlan,
) -> Result<(PcztBytes, PcztBytes), TestError> {
    let created = base.wallet.propose_pczt(payment.clone(), None).await?;
    let proven = base.wallet.prove_pczt(&created).await?;
    let signed = base.wallet.sign_pczt(&proven).await?;
    Ok((created, signed))
}

/// The number of retained PCZTs and of pending PCZT inputs reserved for an extracted
/// transaction.
fn recorded_extraction_counts(ledger: &rusqlite::Connection) -> Result<(u32, u32), TestError> {
    Ok(ledger.query_row(
        "SELECT (SELECT COUNT(*) FROM ext_zally_finalized_pczts),
                (SELECT COUNT(*) FROM ext_zally_pending_pczt_inputs
                 WHERE extracted_tx_id_bytes IS NOT NULL)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// The ZIP 244 transaction ID of the effects of the PCZT the wallet retains for `tx_id`.
async fn retained_effects_tx_id(base: &ChainWallet, tx_id: TxId) -> Result<TxId, TestError> {
    let retained = base
        .storage
        .find_finalized_pczt_bytes(tx_id)
        .await?
        .ok_or(TestError::Fixture("the wallet retains no PCZT"))?;
    let effects = pczt::Pczt::parse(&retained)
        .map_err(|_| TestError::Fixture("retained PCZT parsing"))?
        .into_effects()
        .map_err(|_| TestError::Fixture("retained PCZT effects"))?;
    let effects_tx_id = to_txid(
        effects.version(),
        effects.consensus_branch_id(),
        &effects
            .digest(TxIdDigester, &())
            .map_err(|_| TestError::Fixture("the PCZT effects have no digest"))?,
    )
    .ok_or(TestError::Fixture("retained PCZT transaction ID"))?;
    Ok(TxId::from_bytes(*effects_tx_id.as_ref()))
}

fn submitted_transaction(submitter: &MockSubmitter) -> Result<Transaction, TestError> {
    let transactions = submitter.handle().submitted_bytes();
    let [raw] = transactions.as_slice() else {
        return Err(TestError::Fixture("expected exactly one submission"));
    };
    Ok(Transaction::read(raw.as_slice(), BranchId::Nu7)?)
}

/// Drops the wallet and its storage, then opens them again from the same files.
async fn reopen(base: ChainWallet) -> Result<ChainWallet, TestError> {
    let ChainWallet {
        temp,
        wallet,
        storage,
        account_id,
        chain,
        chain_handle,
        network,
        seed,
    } = base;
    drop(wallet);
    drop(storage);
    let storage = Sqlite::new(
        SqliteOptions::for_network(network, temp.db_path()).with_sapling_proving_parameters(
            temp.dir().join(zcash_proofs::SAPLING_SPEND_NAME),
            temp.dir().join(zcash_proofs::SAPLING_OUTPUT_NAME),
        ),
    );
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let (wallet, opened_id) = Wallet::builder(network, sealing, storage.clone())
        .open()
        .await?;
    assert_eq!(opened_id, account_id);
    Ok(ChainWallet {
        temp,
        wallet,
        storage,
        account_id,
        chain,
        chain_handle,
        network,
        seed,
    })
}

/// Rescans to the tip and checks that the rescan finds the note again but not the unmined
/// transaction that spends it, which leaves only the reservation to protect the note.
async fn rescan_finds_the_note(base: &ChainWallet, note_tx_id: TxId) -> Result<(), TestError> {
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    assert_eq!(
        received_tx_ids(base).await?,
        [note_tx_id],
        "the rescan finds the note the transaction spends, without the transaction"
    );
    Ok(())
}

/// Checks that the scan recorded the mined payment's spend and credited its change once.
async fn assert_paid_once(
    base: &ChainWallet,
    note_tx_id: TxId,
    payment_tx_id: TxId,
) -> Result<(), TestError> {
    let unspent = base
        .wallet
        .list_unspent_shielded_notes(base.account_id)
        .await?;
    assert_eq!(
        unspent.iter().map(|note| note.tx_id).collect::<Vec<_>>(),
        [payment_tx_id],
        "the spent note never returns, and the change is the only unspent note"
    );
    let mut received = received_tx_ids(base).await?;
    received.sort_by_key(|tx_id| *tx_id.as_bytes());
    let mut expected = [note_tx_id, payment_tx_id];
    expected.sort_by_key(|tx_id| *tx_id.as_bytes());
    assert_eq!(received, expected, "each note is credited once");
    Ok(())
}

async fn received_tx_ids(base: &ChainWallet) -> Result<Vec<TxId>, TestError> {
    Ok(base
        .wallet
        .list_shielded_receives(base.account_id)
        .await?
        .into_iter()
        .map(|receive| receive.tx_id)
        .collect())
}

/// Runs a sync driver that can resubmit through `submitter` until it waits at `tip_height`.
async fn drive_to_tip(
    base: &ChainWallet,
    submitter: &Arc<MockSubmitter>,
    tip_height: u32,
) -> Result<(), TestError> {
    let handle = start_driver(
        &base.wallet,
        &base.chain,
        Some(submitter),
        fast_driver_options(),
    )?;
    let mut seen = Vec::new();
    wait_for_driver(&handle, &mut seen, |snapshot| {
        snapshot.phase == SyncDriverPhase::Waiting
            && snapshot.scanned_height == Some(BlockHeight::from(tip_height))
            && snapshot.last_fault.is_none()
    })
    .await?;
    handle.close().await?;
    Ok(())
}

async fn advance_to(base: &ChainWallet, tip_height: u32) -> Result<(), TestError> {
    base.chain_handle.advance_tip(BlockHeight::from(tip_height));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    Ok(())
}

async fn is_note_held(wallet: &Wallet, payment: &ProposalPlan) -> Result<bool, TestError> {
    match wallet.propose_pczt(payment.clone(), None).await {
        Ok(competing) => {
            wallet.abandon_pczt(&competing).await?;
            Ok(false)
        }
        Err(WalletError::InsufficientBalance { .. }) => Ok(true),
        Err(other) => Err(other.into()),
    }
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("ledger fixture error: {0}")]
    Ledger(#[from] rusqlite::Error),
    #[error("fixture error: {0}")]
    Setup(#[from] FixtureError),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("PCZT error: {0}")]
    Pczt(#[from] PcztError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("fixture error: {0}")]
    Fixture(&'static str),
}
