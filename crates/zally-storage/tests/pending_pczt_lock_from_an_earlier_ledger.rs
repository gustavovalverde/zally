//! A pending PCZT input that an earlier ledger recorded without its lock expiry takes the
//! expiry of the lock the wallet still holds for the same owner. After a rebuild, the wallet
//! relocks that input once it finds the output again. An input whose lock was already gone
//! is never relocked.
//!
//! A transparent output stands in for the PCZT's input, because the ledger and the upstream
//! lock store treat every pool alike and a storage-level test cannot create a shielded note.
//! The earlier release's lock is taken through `zcash_client_sqlite`'s lock store, as that
//! release did.

use std::path::Path;

use tempfile::TempDir;
use zally_core::{AccountId, BlockHeight, Network, TxId, Zatoshis};
use zally_keys::{SeedMaterial, SeedMaterialError};
use zally_storage::{Sqlite, SqliteOptions, StorageError, TransparentUtxoRow, WalletStorage};
use zcash_client_backend::data_api::locking::LockError;
use zcash_client_backend::data_api::{OutputLockStore as _, WalletRead as _};
use zcash_client_backend::wallet::{LockOwner, OutputRef};
use zcash_client_sqlite::WalletDb;
use zcash_client_sqlite::error::SqliteClientError;
use zcash_client_sqlite::util::SystemClock;
use zcash_protocol::PoolType;
use zcash_transparent::address::Script;

#[path = "fixtures/scan_artifact.rs"]
mod scan_artifact;

const TIP_HEIGHT: u32 = 20;
const MINED_HEIGHT: u32 = 10;
const LOCK_EXPIRY_HEIGHT: u32 = 150;
const HELD_TX_ID: [u8; 32] = [0x61; 32];
const RELEASED_TX_ID: [u8; 32] = [0x62; 32];
const OWNER: [u8; 32] = [0x51; 32];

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

type UpstreamWallet = WalletDb<
    rusqlite::Connection,
    zally_core::NetworkParameters,
    SystemClock,
    rand::rand_core::UnwrapErr<rand::rngs::SysRng>,
>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_earlier_ledgers_pending_pczt_input_keeps_its_lock_across_a_rebuild()
-> Result<(), TestError> {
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
    let utxos = owned_utxos(&storage, account_id).await?;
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
    let ledger = rusqlite::Connection::open(&db_path)?;
    for tx_id in [HELD_TX_ID, RELEASED_TX_ID] {
        ledger.execute(
            "INSERT INTO ext_zally_pending_pczt_inputs \
                 (lock_owner, pool_code, tx_id_bytes, output_index) \
             VALUES (?1, 0, ?2, 0)",
            [OWNER.as_slice(), tx_id.as_slice()],
        )?;
    }
    drop(ledger);

    let storage = open(&db_path, network).await?;
    assert_eq!(
        recorded_lock_expiry_heights(&db_path)?,
        vec![
            (HELD_TX_ID, Some(LOCK_EXPIRY_HEIGHT)),
            (RELEASED_TX_ID, None)
        ],
        "opening records the expiry of the lock the wallet still holds, and no other"
    );

    storage.recreate_with_account(&seed, birthday).await?;
    storage
        .update_chain_tip(BlockHeight::from(TIP_HEIGHT))
        .await?;
    storage.record_transparent_utxos(None, utxos).await?;
    assert_eq!(
        locked_outputs(&db_path, network)?,
        Vec::<OutputRef>::new(),
        "the rebuilt wallet finds the outputs without their locks"
    );
    drop(storage);

    let _reopened = open(&db_path, network).await?;
    assert_eq!(
        locked_outputs(&db_path, network)?,
        vec![held],
        "reopening relocks only the input whose lock expiry the ledger recorded"
    );
    let mut upstream = upstream_wallet(&db_path, network)?;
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

async fn open(db_path: &Path, network: Network) -> Result<Sqlite, StorageError> {
    let storage = Sqlite::new(SqliteOptions::for_network(network, db_path.to_path_buf()));
    storage.open_or_create().await?;
    Ok(storage)
}

/// One transparent output to the account for each test transaction.
async fn owned_utxos(
    storage: &Sqlite,
    account_id: AccountId,
) -> Result<Vec<TransparentUtxoRow>, TestError> {
    let transparent = storage
        .derive_next_address_with_transparent(account_id)
        .await?
        .transparent()
        .copied()
        .ok_or(TestError::Fixture(
            "derived address has no transparent receiver",
        ))?;
    let script_pub_key_bytes = Script::from(transparent.script()).0.0;
    let value_zat = Zatoshis::try_from(10_000_u64)
        .map_err(|_| TestError::Fixture("transparent output value"))?;
    Ok([HELD_TX_ID, RELEASED_TX_ID]
        .into_iter()
        .map(|tx_id| {
            TransparentUtxoRow::new(
                TxId::from_bytes(tx_id),
                0,
                value_zat,
                BlockHeight::from(MINED_HEIGHT),
                script_pub_key_bytes.clone(),
            )
        })
        .collect())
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
