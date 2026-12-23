//! An upgrade preserves the account and input reservations of pending PCZTs across a rebuild.
//!
//! A pending PCZT keeps the remaining lifetime of its lock, and an earlier ledger row with no
//! matching lock stays unreserved. Earlier releases deleted an extracted PCZT's rows and left
//! its inputs to the stored transaction's spend records, which a rebuild discards: the upgrade
//! reserves those inputs while the transaction can still be mined, under the owner its retained
//! PCZT carries, and leaves every other retained PCZT alone.
//!
//! A mined spend settles a reserved input in any pool, whichever transaction spent it: the
//! wallet releases the input and keeps the reservation, which takes the input again if a reorg
//! unmines the spend.
//!
//! Most fixtures use transparent outputs to exercise the same upstream lock store as shielded
//! notes. An owner with no matching lock has no account binding.

use std::path::Path;

use tempfile::TempDir;
use zally_core::{AccountId, BlockHeight, Network, OutPoint, TxId, Zatoshis};
use zally_keys::{SeedMaterial, SeedMaterialError};
use zally_storage::{
    Sqlite, SqliteOptions, StorageError, TransparentUnspentSet, TransparentUtxoRow, WalletStorage,
};
use zcash_client_backend::data_api::locking::LockError;
use zcash_client_backend::data_api::{OutputLockStore as _, WalletRead as _};
use zcash_client_backend::wallet::{LockOwner, OutputRef};
use zcash_client_sqlite::WalletDb;
use zcash_client_sqlite::error::SqliteClientError;
use zcash_client_sqlite::util::SystemClock;
use zcash_primitives::transaction::txid::{TxIdDigester, to_txid};
use zcash_protocol::consensus::BranchId;
use zcash_protocol::{PoolType, ShieldedPool};
use zcash_transparent::address::Script;

use crate::scan_artifact;

const TIP_HEIGHT: u32 = 20;
const MINED_HEIGHT: u32 = 10;
const LOCK_EXPIRY_HEIGHT: u32 = 150;
const HELD_TX_ID: [u8; 32] = [0x61; 32];
const RELEASED_TX_ID: [u8; 32] = [0x62; 32];
const OWNER: [u8; 32] = [0x51; 32];
/// Height a mined extracted transaction was mined at.
const SPEND_MINED_HEIGHT: u32 = 15;
/// The Zally PCZT field that names the owner of the PCZT's input locks.
const PCZT_LOCK_OWNER_KEY: &str = "org.zfnd.zally/pczt-lock-owner/v1";
const UNLOCKED_TX_ID: [u8; 32] = [0x63; 32];
const UNLOCKED_OWNER: [u8; 32] = [0x53; 32];

/// The pending PCZT input table as releases before its lock expiry column created it.
const EARLIER_PENDING_PCZT_INPUTS_SQL: &str = "CREATE TABLE ext_zally_pending_pczt_inputs (\
         lock_owner BLOB NOT NULL,\
         pool_code INTEGER NOT NULL,\
         tx_id_bytes BLOB NOT NULL,\
         output_index INTEGER NOT NULL,\
         PRIMARY KEY (lock_owner, pool_code, tx_id_bytes, output_index)\
     );";

/// A pending PCZT input's transaction ID and the lock expiry height the ledger recorded for it.
type RecordedLockExpiry = ([u8; 32], Option<u32>);

/// A pending PCZT input's transaction ID and the key identity and upstream account the ledger
/// recorded for its owner.
type RecordedAccount = ([u8; 32], Option<Vec<u8>>, Option<Vec<u8>>);

type UpstreamWallet = WalletDb<
    rusqlite::Connection,
    zally_core::NetworkParameters,
    SystemClock,
    rand::rand_core::UnwrapErr<rand::rngs::SysRng>,
>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recording_utxos_restores_upgraded_reservations_before_reopen() -> Result<(), TestError> {
    check_recovered_lock(TransparentWrite::Outputs).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recording_an_unspent_set_restores_upgraded_reservations_before_reopen()
-> Result<(), TestError> {
    check_recovered_lock(TransparentWrite::UnspentSet).await
}

enum TransparentWrite {
    Outputs,
    UnspentSet,
}

async fn check_recovered_lock(write: TransparentWrite) -> Result<(), TestError> {
    let temp = TempDir::new()?;
    let db_path = temp.path().join("wallet.db");
    let network = Network::regtest();
    rusqlite::Connection::open(&db_path)?.execute_batch(EARLIER_PENDING_PCZT_INPUTS_SQL)?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])?;
    let birthday = scan_artifact::genesis_tree_state(network, 0, [0; 32]);

    let storage = open(&db_path, network).await?;
    let account_id = storage
        .create_account_for_seed(&seed, birthday.clone())
        .await?;
    storage
        .update_chain_tip(BlockHeight::from(TIP_HEIGHT))
        .await?;
    let utxos = owned_utxos(&storage, account_id, &[HELD_TX_ID, RELEASED_TX_ID]).await?;
    storage
        .record_transparent_utxos(None, utxos.clone())
        .await?;
    drop(storage);

    let held = transparent_output(HELD_TX_ID);
    upstream_wallet(&db_path, network)?.lock_outputs(
        &[held],
        LockOwner::new(OWNER),
        LOCK_EXPIRY_HEIGHT.into(),
    )?;
    record_earlier_ledger_rows(&db_path)?;

    let storage = open(&db_path, network).await?;
    assert_eq!(
        recorded_lock_expiry_heights(&db_path)?,
        vec![
            (HELD_TX_ID, Some(LOCK_EXPIRY_HEIGHT)),
            (RELEASED_TX_ID, None),
            (UNLOCKED_TX_ID, None),
        ],
        "opening records the expiry of the lock the wallet still holds, and no other"
    );
    let creating_account = upstream_account(&db_path, network)?;
    let expected_accounts = owner_accounts(account_id, creating_account);
    assert_eq!(
        recorded_accounts(&db_path)?,
        expected_accounts,
        "opening records the account for every input of an owner whose lock the wallet still \
         holds, and for no other owner"
    );

    storage.recreate_with_account(&seed, birthday).await?;
    storage
        .update_chain_tip(BlockHeight::from(TIP_HEIGHT))
        .await?;
    assert_eq!(locked_outputs(&db_path, network)?, Vec::<OutputRef>::new());
    record_recovered_outputs(&storage, network, utxos, write).await?;
    assert_eq!(
        locked_outputs(&db_path, network)?,
        vec![held],
        "the write relocks the reserved output before any later scan or reopen"
    );
    // Reproduce a crash between recording an output and restoring its lock.
    assert!(upstream_wallet(&db_path, network)?.unlock_output(&held, LockOwner::new(OWNER))?);
    drop(storage);

    assert_ne!(upstream_account(&db_path, network)?, creating_account);
    assert_eq!(
        recorded_accounts(&db_path)?,
        expected_accounts,
        "the rebuild keeps the account the reservation was created for"
    );

    check_reopened_lock_owner(&db_path, network, held).await
}

async fn check_reopened_lock_owner(
    db_path: &Path,
    network: Network,
    held: OutputRef,
) -> Result<(), TestError> {
    let _reopened = open(db_path, network).await?;
    assert_eq!(
        locked_outputs(db_path, network)?,
        vec![held],
        "reopening relocks only the input whose lock expiry the ledger recorded"
    );
    let mut upstream = upstream_wallet(db_path, network)?;
    assert!(
        matches!(
            upstream.lock_outputs(&[held], LockOwner::new([0x52; 32]), 200.into()),
            Err(LockError::LockFailure(_))
        ),
        "another owner cannot take the relocked input"
    );
    assert!(
        upstream.unlock_output(&held, LockOwner::new(OWNER))?,
        "the recorded owner holds the relocked input"
    );
    Ok(())
}

async fn record_recovered_outputs(
    storage: &Sqlite,
    network: Network,
    utxos: Vec<TransparentUtxoRow>,
    write: TransparentWrite,
) -> Result<(), TestError> {
    match write {
        TransparentWrite::Outputs => {
            assert_eq!(storage.record_transparent_utxos(None, utxos).await?, 2);
        }
        TransparentWrite::UnspentSet => {
            let receiver = utxos
                .first()
                .ok_or(TestError::Fixture("missing transparent receiver"))?;
            let set = TransparentUnspentSet::new(
                network,
                receiver.script_pub_key_bytes.clone(),
                BlockHeight::from(TIP_HEIGHT),
                utxos,
            );
            let recorded = storage.record_transparent_unspent_set(None, set).await?;
            assert_eq!(recorded.recorded_count, 2);
            assert_eq!(recorded.retired_outpoints, Vec::<OutPoint>::new());
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_earlier_releases_extracted_pczt_keeps_its_inputs_reserved_across_a_rebuild()
-> Result<(), TestError> {
    let pending = Extraction::unmined([0x71; 32], Some([0x81; 32]), LOCK_EXPIRY_HEIGHT);
    let never_expiring = Extraction::unmined([0x72; 32], Some([0x82; 32]), 0);
    let mined = Extraction {
        mined_height: Some(SPEND_MINED_HEIGHT),
        ..Extraction::unmined([0x73; 32], Some([0x83; 32]), LOCK_EXPIRY_HEIGHT)
    };
    let expired = Extraction::unmined([0x74; 32], Some([0x84; 32]), TIP_HEIGHT);
    let unowned = Extraction::unmined([0x75; 32], None, LOCK_EXPIRY_HEIGHT);
    let retained_elsewhere = Extraction::unmined([0x76; 32], Some([0x86; 32]), LOCK_EXPIRY_HEIGHT);
    let earlier = EarlierWallet::create(&[
        &pending,
        &never_expiring,
        &mined,
        &expired,
        &unowned,
        &retained_elsewhere,
    ])
    .await?;
    let ledger = rusqlite::Connection::open(&earlier.db_path)?;
    let reservations = vec![
        reservation(
            &pending,
            record_extraction(&ledger, &pending)?,
            LOCK_EXPIRY_HEIGHT,
        )?,
        reservation(
            &never_expiring,
            record_extraction(&ledger, &never_expiring)?,
            u32::MAX,
        )?,
    ];
    for extraction in [&mined, &expired, &unowned] {
        record_extraction(&ledger, extraction)?;
    }
    record_stored_transaction(
        &ledger,
        &retained_elsewhere,
        [0x96; 32],
        &pczt_bytes(&retained_elsewhere)?,
    )?;
    drop(ledger);

    earlier.upgrade_and_rebuild().await?;
    let reopened = open(&earlier.db_path, earlier.network).await?;
    assert_eq!(
        output_locks(&earlier.db_path)?,
        reservations
            .iter()
            .map(|&(funding_tx_id, owner, lock_expiry_height, _)| {
                (funding_tx_id, owner, lock_expiry_height)
            })
            .collect::<Vec<_>>(),
        "the rebuilt wallet keeps only the inputs of a transaction that can still be mined \
         reserved, under its PCZT's owner, through the transaction's expiry height"
    );
    assert_eq!(
        pending_pczt_rows(&earlier.db_path)?,
        reservations,
        "each reservation names the extracted transaction"
    );
    assert!(
        matches!(
            upstream_wallet(&earlier.db_path, earlier.network)?.lock_outputs(
                &[transparent_output(pending.funding_tx_id)],
                LockOwner::new([0x52; 32]),
                200.into(),
            ),
            Err(LockError::LockFailure(_))
        ),
        "another owner cannot take a reserved input"
    );
    drop(reopened);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pczt_retained_after_the_upgrade_gains_no_reservation_on_a_later_open()
-> Result<(), TestError> {
    let extracted_after_the_upgrade =
        Extraction::unmined([0x77; 32], Some([0x87; 32]), LOCK_EXPIRY_HEIGHT);
    let earlier = EarlierWallet::create(&[&extracted_after_the_upgrade]).await?;
    drop(open(&earlier.db_path, earlier.network).await?);

    let ledger = rusqlite::Connection::open(&earlier.db_path)?;
    record_extraction(&ledger, &extracted_after_the_upgrade)?;
    drop(ledger);
    let _reopened = open(&earlier.db_path, earlier.network).await?;
    assert_eq!(
        pending_pczt_rows(&earlier.db_path)?,
        [],
        "the upgrade runs once, so later opens leave retained PCZTs alone"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_upgrade_reserves_extracted_pczt_inputs_when_it_completes()
-> Result<(), TestError> {
    let pending = Extraction::unmined([0x71; 32], Some([0x81; 32]), LOCK_EXPIRY_HEIGHT);
    let earlier = EarlierWallet::create(&[&pending]).await?;
    let ledger = rusqlite::Connection::open(&earlier.db_path)?;
    let pending_tx_id = record_extraction(&ledger, &pending)?;
    ledger.execute_batch(
        "CREATE TRIGGER interrupt_the_upgrade BEFORE INSERT ON ext_zally_pending_pczt_inputs \
         BEGIN SELECT RAISE(ABORT, 'interrupted'); END;",
    )?;
    drop(ledger);

    assert!(
        matches!(
            open(&earlier.db_path, earlier.network).await,
            Err(StorageError::MigrationFailed { .. })
        ),
        "the interrupted upgrade fails the open"
    );
    let ledger = rusqlite::Connection::open(&earlier.db_path)?;
    let has_extracted_column: bool = ledger.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('ext_zally_pending_pczt_inputs') \
         WHERE name = 'extracted_tx_id_bytes')",
        [],
        |row| row.get(0),
    )?;
    assert!(
        !has_extracted_column,
        "the interrupted upgrade leaves the earlier ledger layout"
    );
    ledger.execute_batch("DROP TRIGGER interrupt_the_upgrade")?;
    drop(ledger);

    let _storage = open(&earlier.db_path, earlier.network).await?;
    assert_eq!(
        pending_pczt_rows(&earlier.db_path)?,
        [reservation(&pending, pending_tx_id, LOCK_EXPIRY_HEIGHT)?],
        "the next open completes the upgrade"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mining_a_never_expiring_transaction_releases_its_reservation_until_a_reorg()
-> Result<(), TestError> {
    let never_expiring = Extraction::unmined([0x78; 32], Some([0x88; 32]), 0);
    let earlier = EarlierWallet::create(&[&never_expiring]).await?;
    let ledger = rusqlite::Connection::open(&earlier.db_path)?;
    let tx_id = record_extraction(&ledger, &never_expiring)?;
    drop(ledger);
    let reserved = vec![(never_expiring.funding_tx_id, [0x88; 32], Some(u32::MAX))];

    drop(open(&earlier.db_path, earlier.network).await?);
    assert_eq!(
        output_locks(&earlier.db_path)?,
        reserved,
        "an unmined transaction keeps its input reserved"
    );

    set_mined_height(&earlier.db_path, tx_id, Some(SPEND_MINED_HEIGHT))?;
    drop(open(&earlier.db_path, earlier.network).await?);
    assert_eq!(
        output_locks(&earlier.db_path)?,
        [],
        "the mined spend releases the input it settles"
    );
    assert_eq!(
        pending_pczt_rows(&earlier.db_path)?,
        [reservation(&never_expiring, tx_id, u32::MAX)?],
        "the ledger keeps the reservation"
    );

    set_mined_height(&earlier.db_path, tx_id, None)?;
    let _reopened = open(&earlier.db_path, earlier.network).await?;
    assert_eq!(
        output_locks(&earlier.db_path)?,
        reserved,
        "a reorg that unmines the transaction restores its reservation"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mined_competing_spend_releases_reserved_inputs_in_every_pool() -> Result<(), TestError> {
    let temp = TempDir::new()?;
    let db_path = temp.path().join("wallet.db");
    let network = Network::regtest();
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])?;
    let storage = open(&db_path, network).await?;
    let account_id = storage
        .create_account_for_seed(
            &seed,
            scan_artifact::genesis_tree_state(network, 0, [0; 32]),
        )
        .await?;
    storage
        .update_chain_tip(BlockHeight::from(TIP_HEIGHT))
        .await?;
    let (spent_tx_id, unspent_tx_id) = ([0x90; 32], [0x91; 32]);
    let utxos = owned_utxos(&storage, account_id, &[spent_tx_id, unspent_tx_id]).await?;
    storage.record_transparent_utxos(None, utxos).await?;
    drop(storage);

    let ledger = rusqlite::Connection::open(&db_path)?;
    let mut spent = vec![transparent_output(spent_tx_id)];
    for (pool, funding_tx_id) in [
        (ShieldedPool::Sapling, [0x92; 32]),
        (ShieldedPool::Orchard, [0x93; 32]),
        (ShieldedPool::Ironwood, [0x94; 32]),
    ] {
        spent.push(record_received_note(&ledger, pool, funding_tx_id)?);
    }
    let pczt_owner = [0x89; 32];
    record_reservation(&ledger, pczt_owner, &spent, LOCK_EXPIRY_HEIGHT)?;
    upstream_wallet(&db_path, network)?.lock_outputs(
        &spent,
        LockOwner::new(pczt_owner),
        LOCK_EXPIRY_HEIGHT.into(),
    )?;
    record_mined_spend(&ledger, [0x95; 32], &spent)?;
    let unspent = transparent_output(unspent_tx_id);
    let (earlier_owner, later_owner) = ([0x8a; 32], [0x8b; 32]);
    record_reservation(&ledger, earlier_owner, &[unspent], LOCK_EXPIRY_HEIGHT)?;
    record_reservation(&ledger, later_owner, &[unspent], u32::MAX)?;
    drop(ledger);

    let _reopened = open(&db_path, network).await?;
    assert_eq!(
        locked_outputs(&db_path, network)?,
        vec![unspent],
        "a mined spend by another transaction releases the reserved input in every pool"
    );
    assert_eq!(
        output_locks(&db_path)?,
        vec![(unspent_tx_id, later_owner, Some(u32::MAX))],
        "the latest reservation of an unspent input still takes it"
    );
    Ok(())
}

/// A transaction an earlier release extracted from a PCZT, spending the output
/// `funding_tx_id` created.
struct Extraction {
    funding_tx_id: [u8; 32],
    lock_owner: Option<[u8; 32]>,
    expiry_height: u32,
    mined_height: Option<u32>,
}

impl Extraction {
    const fn unmined(
        funding_tx_id: [u8; 32],
        lock_owner: Option<[u8; 32]>,
        expiry_height: u32,
    ) -> Self {
        Self {
            funding_tx_id,
            lock_owner,
            expiry_height,
            mined_height: None,
        }
    }
}

/// The pending PCZT input row that reserves `extraction`'s input for the extracted transaction
/// `tx_id` through `lock_expiry_height`.
fn reservation(
    extraction: &Extraction,
    tx_id: [u8; 32],
    lock_expiry_height: u32,
) -> Result<PendingPcztRow, TestError> {
    let owner = extraction
        .lock_owner
        .ok_or(TestError::Fixture("the extraction has no lock owner"))?;
    Ok((
        extraction.funding_tx_id,
        owner,
        Some(lock_expiry_height),
        Some(tx_id),
    ))
}

/// A wallet database as an earlier release left it, before any extraction is recorded.
struct EarlierWallet {
    _temp: TempDir,
    db_path: std::path::PathBuf,
    network: Network,
    seed: SeedMaterial,
    birthday: zally_core::TreeStateArtifact,
    utxos: Vec<TransparentUtxoRow>,
}

impl EarlierWallet {
    /// Creates a wallet that owns the output each extraction spends, with the pending PCZT
    /// input table in its earlier layout and without the rows extraction deleted.
    async fn create(extractions: &[&Extraction]) -> Result<Self, TestError> {
        let temp = TempDir::new()?;
        let db_path = temp.path().join("wallet.db");
        let network = Network::regtest();
        let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])?;
        let birthday = scan_artifact::genesis_tree_state(network, 0, [0; 32]);
        let storage = open(&db_path, network).await?;
        let account_id = storage
            .create_account_for_seed(&seed, birthday.clone())
            .await?;
        storage
            .update_chain_tip(BlockHeight::from(TIP_HEIGHT))
            .await?;
        let funding_tx_ids = extractions
            .iter()
            .map(|extraction| extraction.funding_tx_id)
            .collect::<Vec<_>>();
        let utxos = owned_utxos(&storage, account_id, &funding_tx_ids).await?;
        storage
            .record_transparent_utxos(None, utxos.clone())
            .await?;
        drop(storage);
        rusqlite::Connection::open(&db_path)?.execute_batch(&format!(
            "DROP TABLE ext_zally_pending_pczt_inputs; {EARLIER_PENDING_PCZT_INPUTS_SQL}"
        ))?;
        Ok(Self {
            _temp: temp,
            db_path,
            network,
            seed,
            birthday,
            utxos,
        })
    }

    /// Opens the wallet on this release, then rebuilds it from its birthday and finds its
    /// outputs again.
    async fn upgrade_and_rebuild(&self) -> Result<(), TestError> {
        let storage = open(&self.db_path, self.network).await?;
        storage
            .recreate_with_account(&self.seed, self.birthday.clone())
            .await?;
        storage
            .update_chain_tip(BlockHeight::from(TIP_HEIGHT))
            .await?;
        storage
            .record_transparent_utxos(None, self.utxos.clone())
            .await?;
        Ok(())
    }
}

/// Records what an earlier release kept after extracting `extraction`'s PCZT, and returns the
/// transaction's ID.
fn record_extraction(
    ledger: &rusqlite::Connection,
    extraction: &Extraction,
) -> Result<[u8; 32], TestError> {
    let pczt_bytes = pczt_bytes(extraction)?;
    let tx_id = extracted_tx_id(&pczt_bytes)?;
    record_stored_transaction(ledger, extraction, tx_id, &pczt_bytes)?;
    Ok(tx_id)
}

/// Records the stored transaction `tx_id`, its spend of `extraction`'s output, and the PCZT
/// the ledger retains under `tx_id`.
fn record_stored_transaction(
    ledger: &rusqlite::Connection,
    extraction: &Extraction,
    tx_id: [u8; 32],
    pczt_bytes: &[u8],
) -> Result<(), TestError> {
    ledger.execute(
        "INSERT INTO transactions (txid, expiry_height, mined_height, min_observed_height) \
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![
            tx_id.as_slice(),
            extraction.expiry_height,
            extraction.mined_height,
            MINED_HEIGHT,
        ],
    )?;
    ledger.execute(
        "INSERT INTO transparent_received_output_spends \
             (transparent_received_output_id, transaction_id) \
         SELECT output.id, spending.id_tx FROM transparent_received_outputs output \
         JOIN transactions funding ON funding.id_tx = output.transaction_id \
         JOIN transactions spending ON spending.txid = ?2 \
         WHERE funding.txid = ?1 AND output.output_index = 0",
        [extraction.funding_tx_id.as_slice(), tx_id.as_slice()],
    )?;
    ledger.execute(
        "INSERT INTO ext_zally_finalized_pczts (tx_id_bytes, pczt_bytes) VALUES (?1, ?2)",
        rusqlite::params![tx_id.as_slice(), pczt_bytes],
    )?;
    Ok(())
}

/// A PCZT for `extraction`'s transaction, carrying its lock owner when it has one. Each
/// funding transaction gives the PCZT a distinct lock time, and so a distinct transaction.
fn pczt_bytes(extraction: &Extraction) -> Result<Vec<u8>, TestError> {
    let created = pczt::roles::creator::Creator::new(
        u32::from(BranchId::Nu6),
        extraction.expiry_height,
        1,
        None,
        None,
    )
    .map_err(|_| TestError::Fixture("PCZT creation"))?
    .with_fallback_lock_time(u32::from(extraction.funding_tx_id[0]))
    .build()
    .map_err(|_| TestError::Fixture("PCZT creation"))?;
    let pczt = match extraction.lock_owner {
        Some(owner) => pczt::roles::updater::Updater::new(created)
            .map_err(|_| TestError::Fixture("PCZT updater"))?
            .update_global_with(|mut global| {
                global.set_proprietary(PCZT_LOCK_OWNER_KEY.to_owned(), owner.to_vec());
            })
            .finish(),
        None => created,
    };
    pczt.serialize()
        .map_err(|_| TestError::Fixture("PCZT serialization"))
}

/// The ZIP 244 transaction ID of the transaction a PCZT produces.
fn extracted_tx_id(pczt_bytes: &[u8]) -> Result<[u8; 32], TestError> {
    let effects = pczt::Pczt::parse(pczt_bytes)
        .map_err(|_| TestError::Fixture("PCZT parsing"))?
        .into_effects()
        .map_err(|_| TestError::Fixture("PCZT effects"))?;
    let digest = effects
        .digest(TxIdDigester, &())
        .map_err(|_| TestError::Fixture("PCZT digest"))?;
    let tx_id = to_txid(effects.version(), effects.consensus_branch_id(), &digest)
        .ok_or(TestError::Fixture("PCZT transaction ID"))?;
    Ok(*tx_id.as_ref())
}

/// A locked output's transaction ID, lock owner, and lock expiry height.
type OutputLock = ([u8; 32], [u8; 32], Option<u32>);

fn output_locks(db_path: &Path) -> Result<Vec<OutputLock>, TestError> {
    let ledger = rusqlite::Connection::open(db_path)?;
    let mut statement = ledger.prepare(
        "SELECT funding.txid, output.lock_owner, output.lock_expiry_height \
         FROM transparent_received_outputs output \
         JOIN transactions funding ON funding.id_tx = output.transaction_id \
         WHERE output.lock_owner IS NOT NULL ORDER BY funding.txid",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Each pending PCZT input row's transaction ID, lock owner, lock expiry height, and
/// extracted transaction ID.
type PendingPcztRow = ([u8; 32], [u8; 32], Option<u32>, Option<[u8; 32]>);

fn pending_pczt_rows(db_path: &Path) -> Result<Vec<PendingPcztRow>, TestError> {
    let ledger = rusqlite::Connection::open(db_path)?;
    let mut statement = ledger.prepare(
        "SELECT tx_id_bytes, lock_owner, lock_expiry_height, extracted_tx_id_bytes \
         FROM ext_zally_pending_pczt_inputs ORDER BY tx_id_bytes",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

async fn open(db_path: &Path, network: Network) -> Result<Sqlite, StorageError> {
    let storage = Sqlite::new(SqliteOptions::for_network(network, db_path.to_path_buf()));
    storage.open_or_create().await?;
    Ok(storage)
}

/// One transparent output to the account for each of `funding_tx_ids`.
async fn owned_utxos(
    storage: &Sqlite,
    account_id: AccountId,
    funding_tx_ids: &[[u8; 32]],
) -> Result<Vec<TransparentUtxoRow>, TestError> {
    let transparent = storage
        .derive_next_address_with_transparent(account_id)
        .await?
        .transparent()
        .copied()
        .ok_or(TestError::Fixture(
            "derived address has no transparent receiver",
        ))?;
    let script_pub_key_bytes = Script::from(
        transparent
            .legacy()
            .ok_or(TestError::Fixture("the receiver is not a legacy one"))?
            .script(),
    )
    .0
    .0;
    let amount_zat = Zatoshis::try_from(10_000_u64)
        .map_err(|_| TestError::Fixture("transparent output value"))?;
    Ok(funding_tx_ids
        .iter()
        .map(|tx_id| {
            TransparentUtxoRow::new(
                TxId::from_bytes(*tx_id),
                0,
                amount_zat,
                BlockHeight::from(MINED_HEIGHT),
                script_pub_key_bytes.clone(),
            )
        })
        .collect())
}

/// Pending PCZT inputs as the earlier ledger recorded them: two for the owner whose lock the
/// wallet holds on one of them, and one for an owner that holds no lock.
fn record_earlier_ledger_rows(db_path: &Path) -> Result<(), TestError> {
    let ledger = rusqlite::Connection::open(db_path)?;
    for (owner, tx_id) in [
        (OWNER, HELD_TX_ID),
        (OWNER, RELEASED_TX_ID),
        (UNLOCKED_OWNER, UNLOCKED_TX_ID),
    ] {
        ledger.execute(
            "INSERT INTO ext_zally_pending_pczt_inputs \
                 (lock_owner, pool_code, tx_id_bytes, output_index) \
             VALUES (?1, 0, ?2, 0)",
            [owner.as_slice(), tx_id.as_slice()],
        )?;
    }
    Ok(())
}

fn transparent_output(tx_id: [u8; 32]) -> OutputRef {
    OutputRef::new(
        zcash_protocol::TxId::from_bytes(tx_id),
        PoolType::Transparent,
        0,
    )
}

fn upstream_wallet(db_path: &Path, network: Network) -> Result<UpstreamWallet, TestError> {
    Ok(WalletDb::for_path(
        db_path,
        network.to_parameters(),
        SystemClock,
        rand::rand_core::UnwrapErr(rand::rngs::SysRng),
    )?)
}

fn locked_outputs(db_path: &Path, network: Network) -> Result<Vec<OutputRef>, TestError> {
    let upstream = upstream_wallet(db_path, network)?;
    let mut locked = Vec::new();
    for account in upstream.get_account_ids()? {
        locked.extend(upstream.get_locked_outputs(account)?);
    }
    Ok(locked)
}

fn set_mined_height(
    db_path: &Path,
    tx_id: [u8; 32],
    mined_height: Option<u32>,
) -> Result<(), TestError> {
    rusqlite::Connection::open(db_path)?.execute(
        "UPDATE transactions SET mined_height = ?2 WHERE txid = ?1",
        rusqlite::params![tx_id.as_slice(), mined_height],
    )?;
    Ok(())
}

/// A pool's pending PCZT pool code, and the upstream tables of its received outputs and their
/// spends.
struct PoolTables {
    pool_code: u8,
    table: &'static str,
    index_column: &'static str,
    spends_table: &'static str,
    spends_output_column: &'static str,
}

const fn pool_tables(pool: PoolType) -> PoolTables {
    match pool {
        PoolType::Transparent => PoolTables {
            pool_code: 0,
            table: "transparent_received_outputs",
            index_column: "output_index",
            spends_table: "transparent_received_output_spends",
            spends_output_column: "transparent_received_output_id",
        },
        PoolType::Shielded(ShieldedPool::Sapling) => PoolTables {
            pool_code: 1,
            table: "sapling_received_notes",
            index_column: "output_index",
            spends_table: "sapling_received_note_spends",
            spends_output_column: "sapling_received_note_id",
        },
        PoolType::Shielded(ShieldedPool::Orchard) => PoolTables {
            pool_code: 2,
            table: "orchard_received_notes",
            index_column: "action_index",
            spends_table: "orchard_received_note_spends",
            spends_output_column: "orchard_received_note_id",
        },
        PoolType::Shielded(ShieldedPool::Ironwood) => PoolTables {
            pool_code: 3,
            table: "ironwood_received_notes",
            index_column: "action_index",
            spends_table: "ironwood_received_note_spends",
            spends_output_column: "ironwood_received_note_id",
        },
    }
}

/// Records a note the account received in `pool` at index 0 of the mined transaction
/// `funding_tx_id`.
fn record_received_note(
    ledger: &rusqlite::Connection,
    pool: ShieldedPool,
    funding_tx_id: [u8; 32],
) -> Result<OutputRef, TestError> {
    ledger.execute(
        "INSERT INTO transactions (txid, mined_height, min_observed_height) VALUES (?1, ?2, ?2)",
        rusqlite::params![funding_tx_id.as_slice(), MINED_HEIGHT],
    )?;
    let (table, note_columns, note_fields) = match pool {
        ShieldedPool::Sapling => (
            "sapling_received_notes",
            "output_index, rcm",
            "0, zeroblob(32)",
        ),
        ShieldedPool::Orchard => (
            "orchard_received_notes",
            "action_index, rho, rseed",
            "0, zeroblob(32), zeroblob(32)",
        ),
        ShieldedPool::Ironwood => (
            "ironwood_received_notes",
            "action_index, rho, rseed, note_version",
            "0, zeroblob(32), zeroblob(32), 2",
        ),
    };
    ledger.execute(
        &format!(
            "INSERT INTO {table} \
                 (transaction_id, account_id, diversifier, value, is_change, {note_columns}) \
             SELECT funding.id_tx, account.id, zeroblob(11), 10000, 0, {note_fields} \
             FROM transactions funding, accounts account WHERE funding.txid = ?1"
        ),
        [funding_tx_id.as_slice()],
    )?;
    Ok(OutputRef::new(
        zcash_protocol::TxId::from_bytes(funding_tx_id),
        PoolType::Shielded(pool),
        0,
    ))
}

/// Records the pending PCZT input rows that reserve `inputs` for `lock_owner` through
/// `lock_expiry_height`.
fn record_reservation(
    ledger: &rusqlite::Connection,
    lock_owner: [u8; 32],
    inputs: &[OutputRef],
    lock_expiry_height: u32,
) -> Result<(), TestError> {
    for input in inputs {
        ledger.execute(
            "INSERT INTO ext_zally_pending_pczt_inputs \
                 (lock_owner, pool_code, tx_id_bytes, output_index, lock_expiry_height) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                lock_owner.as_slice(),
                pool_tables(input.pool()).pool_code,
                input.txid().as_ref().as_slice(),
                input.output_index(),
                lock_expiry_height,
            ],
        )?;
    }
    Ok(())
}

/// Records the transaction `spending_tx_id`, mined at the spend height, spending `inputs`.
fn record_mined_spend(
    ledger: &rusqlite::Connection,
    spending_tx_id: [u8; 32],
    inputs: &[OutputRef],
) -> Result<(), TestError> {
    ledger.execute(
        "INSERT INTO transactions (txid, expiry_height, mined_height, min_observed_height) \
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![
            spending_tx_id.as_slice(),
            LOCK_EXPIRY_HEIGHT,
            SPEND_MINED_HEIGHT,
            MINED_HEIGHT,
        ],
    )?;
    for input in inputs {
        let PoolTables {
            table,
            index_column,
            spends_table,
            spends_output_column,
            ..
        } = pool_tables(input.pool());
        ledger.execute(
            &format!(
                "INSERT INTO {spends_table} ({spends_output_column}, transaction_id) \
                 SELECT received.id, spending.id_tx FROM {table} received \
                 JOIN transactions funding ON funding.id_tx = received.transaction_id \
                 JOIN transactions spending ON spending.txid = ?3 \
                 WHERE funding.txid = ?1 AND received.{index_column} = ?2"
            ),
            rusqlite::params![
                input.txid().as_ref().as_slice(),
                input.output_index(),
                spending_tx_id.as_slice(),
            ],
        )?;
    }
    Ok(())
}

/// The `zcash_client_sqlite` UUID of the wallet's only account.
fn upstream_account(db_path: &Path, network: Network) -> Result<uuid::Uuid, TestError> {
    upstream_wallet(db_path, network)?
        .get_account_ids()?
        .first()
        .map(zcash_client_sqlite::AccountUuid::expose_uuid)
        .ok_or(TestError::Fixture("the wallet has no account"))
}

/// The account each test input records once opening finds its owner's lock: the key identity
/// and the upstream account that created the reservation.
fn owner_accounts(account_id: AccountId, creating_account: uuid::Uuid) -> Vec<RecordedAccount> {
    let account_id = Some(account_id.as_uuid().as_bytes().to_vec());
    let creating_account = Some(creating_account.as_bytes().to_vec());
    vec![
        (HELD_TX_ID, account_id.clone(), creating_account.clone()),
        (RELEASED_TX_ID, account_id, creating_account),
        (UNLOCKED_TX_ID, None, None),
    ]
}

fn recorded_accounts(db_path: &Path) -> Result<Vec<RecordedAccount>, TestError> {
    let ledger = rusqlite::Connection::open(db_path)?;
    let mut statement = ledger.prepare(
        "SELECT tx_id_bytes, account_id, account_uuid FROM ext_zally_pending_pczt_inputs \
         ORDER BY tx_id_bytes",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn recorded_lock_expiry_heights(db_path: &Path) -> Result<Vec<RecordedLockExpiry>, TestError> {
    let ledger = rusqlite::Connection::open(db_path)?;
    let mut statement = ledger.prepare(
        "SELECT tx_id_bytes, lock_expiry_height FROM ext_zally_pending_pczt_inputs \
         ORDER BY tx_id_bytes",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("wallet database error: {0}")]
    WalletDb(#[from] SqliteClientError),
    #[error("lock error: {0}")]
    Lock(#[from] LockError<SqliteClientError>),
    #[error("seed error: {0}")]
    Seed(#[from] SeedMaterialError),
    #[error("fixture error: {0}")]
    Fixture(&'static str),
}
