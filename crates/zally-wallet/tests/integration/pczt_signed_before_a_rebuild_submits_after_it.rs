//! A PCZT signed before a rebuild from the birthday still submits after the rebuild.
//!
//! A rebuild creates the wallet's account again under a new database identity, while the
//! PCZT names the identity it was created under. The wallet keeps the PCZT's input reserved
//! across rebuilds and reopens, and extraction stores the transaction for the rebuilt account.
//! The wallet retains the signed PCZT bytes exactly as the caller supplied them. A reservation
//! recorded by Zally 0.3.0 whose lock the wallet still held when it upgraded behaves the same,
//! and so does a PCZT that Zally 0.3.0 extracted without submitting.
//!
//! The wallet owns one Ironwood note on the branch-aware mock chain, so the PCZT needs no
//! Sapling proving parameters.

use std::path::Path;

use zally_chain::ShieldedPool;
use zally_core::{
    BlockHeight, CompactChainMetadata, IdempotencyKey, Network, PaymentRecipient, TxId, Zatoshis,
};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions};
use zally_pczt::{PcztBytes, PcztError};
use zally_storage::{Sqlite, SqliteOptions, WalletStorage as _};
use zally_testkit::{MockCommitmentTrees, MockSubmitter, TempWalletPath};
use zally_wallet::{ProposalPlan, ShieldTransparentPlan, Wallet, WalletError};
use zcash_primitives::transaction::Transaction;
use zcash_primitives::transaction::txid::{TxIdDigester, to_txid};
use zcash_protocol::consensus::BranchId;

use super::ironwood_note_fixtures::{
    TestError as IronwoodFixtureError, compact_shielding, ironwood_frontier_bytes,
};
use super::reorg_fixtures::{
    ChainWallet, FixtureError, PRE_FUNDING_TIP_HEIGHT, SPEND_TIP_HEIGHT, TRANSPARENT_FUNDING_TX_ID,
    chain_wallet, parsed_transaction_id, record_transparent_utxo, sync_to_tip,
    transaction_id_submitter,
};

const PAYMENT_ZAT: u64 = 50_000;
const SHIELDING_KEY: &str = "ironwood-shielding-0001";

/// Rewrites the pending PCZT input table in the shape Zally 0.3.0 created, keeping its rows.
const PENDING_PCZT_INPUTS_AS_0_3_0_SQL: &str = "\
    ALTER TABLE ext_zally_pending_pczt_inputs RENAME TO pending_pczt_inputs_before; \
    CREATE TABLE ext_zally_pending_pczt_inputs (\
        lock_owner BLOB NOT NULL,\
        pool_code INTEGER NOT NULL,\
        tx_id_bytes BLOB NOT NULL,\
        output_index INTEGER NOT NULL,\
        PRIMARY KEY (lock_owner, pool_code, tx_id_bytes, output_index)\
    ); \
    INSERT INTO ext_zally_pending_pczt_inputs \
        SELECT lock_owner, pool_code, tx_id_bytes, output_index FROM pending_pczt_inputs_before; \
    DROP TABLE pending_pczt_inputs_before;";

/// Removes the input rows Zally 0.3.0 deleted when it extracted their PCZT.
const EXTRACTED_PCZT_INPUTS_AS_0_3_0_SQL: &str =
    "DELETE FROM ext_zally_pending_pczt_inputs WHERE extracted_tx_id_bytes IS NOT NULL;";

/// A key identity other than the wallet's.
const ANOTHER_ACCOUNT_ID: [u8; 16] = [0x11; 16];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pczt_signed_before_two_rebuilds_and_a_reopen_submits_after_them() -> Result<(), TestError>
{
    let funded = spendable_ironwood_wallet().await?;
    let signed = funded.signed_payment().await?;

    funded.rebuild_and_rescan().await?;
    assert!(
        funded.is_note_held().await?,
        "the rescan finds the note still reserved for the signed PCZT"
    );
    funded.rebuild_and_rescan().await?;
    let funded = funded.reopen_after(|_| Ok(())).await?;
    assert!(
        funded.is_note_held().await?,
        "a second rebuild and a reopen keep the reservation"
    );

    funded.assert_submits(&signed).await?;

    funded.rebuild_and_rescan().await?;
    let tx_id = funded.base.wallet.extract_pczt(&signed).await?;
    assert_eq!(tx_id, committed_tx_id(&signed)?);
    assert_eq!(
        funded
            .base
            .storage
            .find_finalized_pczt_bytes(tx_id)
            .await?
            .as_deref(),
        Some(signed.as_bytes()),
        "repeating extraction after another rebuild retains the original signed bytes"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pczt_signed_on_zally_0_3_0_submits_after_an_upgrade_and_two_rebuilds()
-> Result<(), TestError> {
    let funded = spendable_ironwood_wallet().await?;
    let signed = funded.signed_payment().await?;

    let funded = funded
        .reopen_after(|db_path| {
            let ledger = rusqlite::Connection::open(db_path)?;
            ledger.execute_batch(PENDING_PCZT_INPUTS_AS_0_3_0_SQL)?;
            let row_count: i64 = ledger.query_row(
                "SELECT COUNT(*) FROM ext_zally_pending_pczt_inputs",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(row_count, 1, "the PCZT spends the wallet's only note");
            Ok(())
        })
        .await?;
    funded.rebuild_and_rescan().await?;
    funded.rebuild_and_rescan().await?;
    assert!(
        funded.is_note_held().await?,
        "the upgraded reservation survives both rebuilds"
    );

    funded.assert_submits(&signed).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pczt_extracted_on_zally_0_3_0_submits_after_an_upgrade_and_a_rebuild()
-> Result<(), TestError> {
    let funded = spendable_ironwood_wallet().await?;
    let signed = funded.signed_payment().await?;
    let extracting_account = upstream_account_uuid(&funded.base.temp.db_path())?;

    let funded = funded.extract_on_zally_0_3_0_and_upgrade(&signed).await?;
    let original_account = vec![(
        Some(funded.base.account_id.as_uuid().as_bytes().to_vec()),
        Some(extracting_account.clone()),
    )];
    assert_eq!(
        recorded_accounts(&funded.base.temp.db_path())?,
        original_account,
        "the upgrade reserves the spent note for the account that extracted the PCZT"
    );

    funded.rebuild_and_rescan().await?;
    assert_ne!(
        upstream_account_uuid(&funded.base.temp.db_path())?,
        extracting_account
    );
    assert_eq!(
        recorded_accounts(&funded.base.temp.db_path())?,
        original_account,
        "the rebuild keeps the account recorded at the upgrade"
    );
    assert!(
        funded.is_note_held().await?,
        "the rebuilt wallet keeps the extracted PCZT's note reserved"
    );

    funded.assert_submits(&signed).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pczt_extracted_on_zally_0_3_0_for_another_account_id_is_refused_after_a_rebuild()
-> Result<(), TestError> {
    let funded = spendable_ironwood_wallet().await?;
    let signed = funded.signed_payment().await?;
    let funded = funded
        .extract_on_zally_0_3_0_and_upgrade(&signed)
        .await?
        .reopen_after(|db_path| {
            rusqlite::Connection::open(db_path)?.execute(
                "UPDATE ext_zally_pending_pczt_inputs SET account_id = ?1",
                [ANOTHER_ACCOUNT_ID.as_slice()],
            )?;
            Ok(())
        })
        .await?;

    funded.rebuild_and_rescan().await?;
    let submitter =
        MockSubmitter::accepting(funded.base.network).with_tx_id_derivation(parsed_transaction_id);
    let refused = funded
        .base
        .wallet
        .extract_and_submit_pczt(&signed, &submitter)
        .await;
    assert!(
        matches!(&refused, Err(error) if !error.is_retryable()),
        "a reservation for another key identity never rebinds the PCZT: {refused:?}"
    );
    assert_eq!(submitter.handle().submission_count(), 0);
    assert!(
        funded.is_note_held().await?,
        "the refusal keeps the note reserved"
    );
    assert_eq!(
        funded
            .base
            .storage
            .find_finalized_pczt_bytes(committed_tx_id(&signed)?)
            .await?
            .as_deref(),
        Some(signed.as_bytes()),
        "the refusal keeps the original signed bytes"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandoned_pczt_signed_before_a_rebuild_is_refused_after_it() -> Result<(), TestError> {
    let funded = spendable_ironwood_wallet().await?;
    let signed = funded.signed_payment().await?;
    funded.base.wallet.abandon_pczt(&signed).await?;

    funded.rebuild_and_rescan().await?;
    let submitter =
        MockSubmitter::accepting(funded.base.network).with_tx_id_derivation(parsed_transaction_id);
    let refused = funded
        .base
        .wallet
        .extract_and_submit_pczt(&signed, &submitter)
        .await;
    assert!(
        matches!(&refused, Err(error) if !error.is_retryable()),
        "a released PCZT no longer belongs to the wallet's records: {refused:?}"
    );
    assert_eq!(submitter.handle().submission_count(), 0);
    assert!(
        !funded.is_note_held().await?,
        "the refusal reserves nothing"
    );
    Ok(())
}

/// A seeded wallet whose only note is a mined Ironwood note it can spend at
/// [`SPEND_TIP_HEIGHT`].
struct IronwoodWallet {
    base: ChainWallet,
    shielding_tx_id: TxId,
}

async fn spendable_ironwood_wallet() -> Result<IronwoodWallet, TestError> {
    let base = chain_wallet(PRE_FUNDING_TIP_HEIGHT - 100).await?;
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    base.chain_handle
        .advance_tip(BlockHeight::from(PRE_FUNDING_TIP_HEIGHT));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    record_transparent_utxo(&base, TRANSPARENT_FUNDING_TX_ID).await?;

    let submitter = transaction_id_submitter(base.network);
    base.wallet
        .shield_transparent_funds(
            ShieldTransparentPlan::new(
                base.account_id,
                IdempotencyKey::try_from(SHIELDING_KEY)
                    .map_err(|_| TestError::Fixture("idempotency key"))?,
                zatoshis(1_000)?,
                &submitter,
            )
            .with_destination_pool(ShieldedPool::Ironwood),
        )
        .await?;
    let raw = submitter
        .handle()
        .submitted_bytes()
        .pop()
        .ok_or(TestError::Fixture("the shielding was not submitted"))?;
    let shielding = Transaction::read(raw.as_slice(), BranchId::Nu7)?;
    let compact = compact_shielding(&shielding)?;
    let ironwood_commitment_tree_size = u32::try_from(compact.ironwood_actions.len())
        .map_err(|_| TestError::Fixture("action count overflows u32"))?;
    base.chain_handle.mine_transactions(
        BlockHeight::from(PRE_FUNDING_TIP_HEIGHT + 1),
        vec![compact],
        MockCommitmentTrees {
            sapling_frontier_bytes: vec![0, 0, 0],
            orchard_frontier_bytes: vec![0, 0, 0],
            ironwood_frontier_bytes: ironwood_frontier_bytes(&shielding)?,
            chain_metadata: CompactChainMetadata {
                sapling_commitment_tree_size: 0,
                orchard_commitment_tree_size: 0,
                ironwood_commitment_tree_size,
            },
        },
    );
    base.chain_handle
        .advance_tip(BlockHeight::from(SPEND_TIP_HEIGHT));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    Ok(IronwoodWallet {
        shielding_tx_id: TxId::from_bytes(*shielding.txid().as_ref()),
        base,
    })
}

impl IronwoodWallet {
    async fn payment(&self) -> Result<ProposalPlan, TestError> {
        let base = &self.base;
        Ok(ProposalPlan::conventional(
            base.account_id,
            PaymentRecipient::UnifiedAddress {
                encoded: base
                    .wallet
                    .derive_next_address(base.account_id)
                    .await?
                    .encode(&base.network.to_parameters()),
                network: base.network,
            },
            zatoshis(PAYMENT_ZAT)?,
            None,
        ))
    }

    /// Proposes, proves, and signs a payment that spends the wallet's only note.
    async fn signed_payment(&self) -> Result<PcztBytes, TestError> {
        let wallet = &self.base.wallet;
        let created = wallet.propose_pczt(self.payment().await?, None).await?;
        let proved = wallet.prove_pczt(&created).await?;
        Ok(wallet.sign_pczt(&proved).await?)
    }

    async fn rebuild_and_rescan(&self) -> Result<(), TestError> {
        let base = &self.base;
        base.wallet.reset_to_birthday(base.chain.as_ref()).await?;
        sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
        assert_eq!(
            base.wallet
                .list_shielded_receives(base.account_id)
                .await?
                .len(),
            1,
            "the rescan finds the wallet's only note"
        );
        Ok(())
    }

    /// Closes the wallet, runs `while_closed` on its database path, and opens the wallet again
    /// from the same database and sealed seed.
    async fn reopen_after(
        self,
        while_closed: impl FnOnce(&Path) -> Result<(), TestError>,
    ) -> Result<Self, TestError> {
        let Self {
            base:
                ChainWallet {
                    temp,
                    wallet,
                    storage,
                    account_id,
                    chain,
                    chain_handle,
                    network,
                    seed,
                },
            shielding_tx_id,
        } = self;
        drop(wallet);
        drop(storage);
        while_closed(&temp.db_path())?;
        let storage = Sqlite::new(storage_options(network, &temp)?);
        let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
        let (wallet, reopened_id) = Wallet::builder(network, sealing, storage.clone())
            .open()
            .await?;
        assert_eq!(reopened_id, account_id);
        Ok(Self {
            base: ChainWallet {
                temp,
                wallet,
                storage,
                account_id,
                chain,
                chain_handle,
                network,
                seed,
            },
            shielding_tx_id,
        })
    }

    /// Extracts `signed` without submitting it, leaves the database as Zally 0.3.0 left it, and
    /// opens the wallet on this release.
    async fn extract_on_zally_0_3_0_and_upgrade(
        self,
        signed: &PcztBytes,
    ) -> Result<Self, TestError> {
        assert_eq!(
            self.base.wallet.extract_pczt(signed).await?,
            committed_tx_id(signed)?
        );
        self.reopen_after(|db_path| {
            let ledger = rusqlite::Connection::open(db_path)?;
            ledger.execute_batch(EXTRACTED_PCZT_INPUTS_AS_0_3_0_SQL)?;
            ledger.execute_batch(PENDING_PCZT_INPUTS_AS_0_3_0_SQL)?;
            assert_eq!(
                recorded_input_count(&ledger)?,
                0,
                "Zally 0.3.0 left the extracted PCZT's note to the stored transaction's spend"
            );
            Ok(())
        })
        .await
    }

    /// Extracts and submits `signed`, and checks what the wallet stored and submitted.
    async fn assert_submits(&self, signed: &PcztBytes) -> Result<(), TestError> {
        let base = &self.base;
        let submitter =
            MockSubmitter::accepting(base.network).with_tx_id_derivation(parsed_transaction_id);
        let outcome = base
            .wallet
            .extract_and_submit_pczt(signed, &submitter)
            .await?;
        assert_eq!(outcome.tx_id(), committed_tx_id(signed)?);
        assert_eq!(
            submitter
                .handle()
                .submitted_bytes()
                .iter()
                .map(|raw| parsed_transaction_id(raw))
                .collect::<Vec<_>>(),
            vec![outcome.tx_id()],
            "the wallet submits the transaction the signed PCZT commits to"
        );
        assert_eq!(
            base.storage
                .find_finalized_pczt_bytes(outcome.tx_id())
                .await?
                .as_deref(),
            Some(signed.as_bytes()),
            "the retained disclosure source is the PCZT the signer produced"
        );
        assert!(
            base.wallet
                .list_unspent_shielded_notes(base.account_id)
                .await?
                .iter()
                .all(|note| note.tx_id != self.shielding_tx_id),
            "the rebuilt account records its own spend of the note"
        );
        Ok(())
    }

    /// Whether the wallet's only note is reserved against another proposal.
    async fn is_note_held(&self) -> Result<bool, TestError> {
        match self
            .base
            .wallet
            .propose_pczt(self.payment().await?, None)
            .await
        {
            Ok(competing) => {
                self.base.wallet.abandon_pczt(&competing).await?;
                Ok(false)
            }
            Err(WalletError::InsufficientBalance { .. }) => Ok(true),
            Err(other) => Err(other.into()),
        }
    }
}

/// The ZIP 244 transaction ID of the effects `pczt` commits to.
fn committed_tx_id(pczt: &PcztBytes) -> Result<TxId, TestError> {
    let effects = pczt
        .parse()?
        .into_effects()
        .map_err(|_| TestError::Fixture("the PCZT has no transaction effects"))?;
    let tx_id = to_txid(
        effects.version(),
        effects.consensus_branch_id(),
        &effects
            .digest(TxIdDigester, &())
            .map_err(|_| TestError::Fixture("the PCZT effects have no digest"))?,
    )
    .ok_or(TestError::Fixture("the PCZT has no ZIP 244 transaction ID"))?;
    Ok(TxId::from_bytes(*tx_id.as_ref()))
}

fn recorded_input_count(ledger: &rusqlite::Connection) -> Result<i64, TestError> {
    Ok(ledger.query_row(
        "SELECT COUNT(*) FROM ext_zally_pending_pczt_inputs",
        [],
        |row| row.get(0),
    )?)
}

/// The key identity and upstream account each pending PCZT input row records.
type RecordedAccount = (Option<Vec<u8>>, Option<Vec<u8>>);

fn recorded_accounts(db_path: &Path) -> Result<Vec<RecordedAccount>, TestError> {
    let ledger = rusqlite::Connection::open(db_path)?;
    let mut statement = ledger.prepare(
        "SELECT account_id, account_uuid FROM ext_zally_pending_pczt_inputs \
         ORDER BY tx_id_bytes",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The `zcash_client_sqlite` UUID of the wallet's only account.
fn upstream_account_uuid(db_path: &Path) -> Result<Vec<u8>, TestError> {
    Ok(rusqlite::Connection::open(db_path)?
        .query_row("SELECT uuid FROM accounts", [], |row| row.get(0))?)
}

fn storage_options(network: Network, temp: &TempWalletPath) -> Result<SqliteOptions, TestError> {
    let spend_path = temp.dir().join(zcash_proofs::SAPLING_SPEND_NAME);
    let output_path = temp.dir().join(zcash_proofs::SAPLING_OUTPUT_NAME);
    if !spend_path.exists() || !output_path.exists() {
        return Err(TestError::Fixture("the chain wallet wrote no parameters"));
    }
    Ok(SqliteOptions::for_network(network, temp.db_path())
        .with_sapling_proving_parameters(spend_path, output_path))
}

fn zatoshis(zat: u64) -> Result<Zatoshis, TestError> {
    Zatoshis::try_from(zat).map_err(|_| TestError::Fixture("zatoshi value out of range"))
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("fixture error: {0}")]
    Setup(#[from] FixtureError),
    #[error("Ironwood fixture error: {0}")]
    IronwoodSetup(#[from] IronwoodFixtureError),
    #[error("PCZT error: {0}")]
    Pczt(#[from] PcztError),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
    #[error("storage error: {0}")]
    Storage(#[from] zally_storage::StorageError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("fixture error: {0}")]
    Fixture(&'static str),
}
