//! `WalletStorage::get_account_ufvk` returns the key the account was created with, tagged
//! with the storage network, only for the account the identifier names.

use tempfile::TempDir;
use zally_core::{AccountId, Network};
use zally_keys::{KeyDerivationError, Mnemonic, SeedMaterial, Ufvk, ViewingKeyError, derive_ufvk};
use zally_storage::{Sqlite, SqliteOptions, StorageError, WalletStorage};

#[path = "fixtures/scan_artifact.rs"]
mod scan_artifact;

fn open_storage(temp: &TempDir) -> Sqlite {
    Sqlite::new(SqliteOptions::for_network(
        Network::regtest(),
        temp.path().join("wallet.db"),
    ))
}

fn genesis_chain_state() -> zally_core::TreeStateArtifact {
    scan_artifact::genesis_tree_state(Network::regtest(), 0, [0; 32])
}

#[tokio::test]
async fn stored_ufvk_matches_the_seed_across_reopen() -> Result<(), TestError> {
    let temp = TempDir::new()?;
    let network = Network::regtest();
    let seed = SeedMaterial::from_mnemonic(&Mnemonic::generate(), "");
    let expected = Ufvk::new(
        network,
        derive_ufvk(network, &seed, zip32::AccountId::ZERO)?,
    )?;

    let storage = open_storage(&temp);
    storage.open_or_create().await?;
    let account_id = storage
        .create_account_for_seed(&seed, genesis_chain_state())
        .await?;
    let created = storage.get_account_ufvk(account_id).await?;
    assert_eq!(created, expected, "storage must return the seed's UFVK");
    assert_eq!(created.network(), network);
    drop(storage);

    let reopened = open_storage(&temp);
    reopened.open_or_create().await?;
    assert_eq!(
        reopened.get_account_ufvk(account_id).await?,
        expected,
        "a reopened database must return the same UFVK"
    );
    Ok(())
}

#[tokio::test]
async fn unknown_account_is_refused() -> Result<(), TestError> {
    let temp = TempDir::new()?;
    let storage = open_storage(&temp);
    storage.open_or_create().await?;
    let stranger = AccountId::from_uuid(uuid::Uuid::new_v4());

    let before_creation = storage.get_account_ufvk(stranger).await;
    assert!(
        matches!(before_creation, Err(StorageError::AccountNotFound)),
        "an empty wallet has no UFVK: {before_creation:?}"
    );

    let seed = SeedMaterial::from_mnemonic(&Mnemonic::generate(), "");
    storage
        .create_account_for_seed(&seed, genesis_chain_state())
        .await?;
    let mismatched = storage.get_account_ufvk(stranger).await;
    assert!(
        matches!(mismatched, Err(StorageError::AccountNotFound)),
        "an identifier that does not name the wallet's account must be refused: {mismatched:?}"
    );
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Derivation(#[from] KeyDerivationError),
    #[error(transparent)]
    ViewingKey(#[from] ViewingKeyError),
}
