//! `Wallet::create` seals the seed of the account it writes, and refuses storage that already
//! holds an account before it generates or seals a seed (CORE-1, CORE-3).

use async_trait::async_trait;
use zally_core::{BlockHeight, Network};
use zally_keys::{
    AgeFileSealing, AgeFileSealingOptions, SealingError, SealingKind, SeedMaterial, SeedSealing,
};
use zally_storage::{Sqlite, SqliteOptions, StorageError, WalletStorage as _};
use zally_testkit::{InMemorySealing, MockChainSource, TempWalletPath};
use zally_wallet::{Wallet, WalletError};

fn storage_at(network: Network, temp: &TempWalletPath) -> Sqlite {
    Sqlite::new(SqliteOptions::for_network(network, temp.db_path()))
}

fn age_sealing_at(temp: &TempWalletPath) -> AgeFileSealing {
    AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()))
}

#[tokio::test]
async fn create_on_empty_storage_seals_the_seed_of_its_account() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let chain = MockChainSource::new(network);
    let sealing = InMemorySealing::new();

    let (wallet, account_id, mnemonic) =
        Wallet::builder(network, sealing.shared_with(), storage_at(network, &temp))
            .create(&chain, BlockHeight::from(1))
            .await?;
    drop(wallet);

    let sealed = sealing.unseal_seed().await?;
    let derived = SeedMaterial::from_mnemonic(&mnemonic, "");
    assert!(
        sealed.expose_secret() == derived.expose_secret(),
        "the sealed seed must be the one the returned mnemonic derives"
    );
    let (_wallet, reopened_id) = Wallet::builder(network, sealing, storage_at(network, &temp))
        .open()
        .await?;
    assert_eq!(reopened_id, account_id);
    Ok(())
}

/// Sealing whose writes fail, so a create that reaches it stops before the account.
struct UnwritableSealing;

#[async_trait]
impl SeedSealing for UnwritableSealing {
    fn kind(&self) -> SealingKind {
        SealingKind::Custom
    }

    async fn seal_seed(&self, _seed: &SeedMaterial) -> Result<(), SealingError> {
        Err(SealingError::WriteFailed {
            reason: "unwritable".into(),
        })
    }

    async fn unseal_seed(&self) -> Result<SeedMaterial, SealingError> {
        Err(SealingError::NoSealedSeed)
    }
}

#[tokio::test]
async fn create_writes_no_account_when_the_seed_cannot_be_sealed() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let chain = MockChainSource::new(network);
    let storage = storage_at(network, &temp);

    let outcome = Wallet::builder(network, UnwritableSealing, storage.clone())
        .create(&chain, BlockHeight::from(1))
        .await;
    assert!(
        matches!(
            outcome,
            Err(WalletError::Sealing(SealingError::WriteFailed { .. }))
        ),
        "{:?}",
        outcome.map(|(_, account_id, _)| account_id)
    );
    assert!(
        matches!(
            storage.account_birthday().await,
            Err(StorageError::AccountNotFound)
        ),
        "no account may be written before its seed is sealed"
    );
    Ok(())
}

#[tokio::test]
async fn create_on_an_imported_ufvk_account_seals_nothing() -> Result<(), TestError> {
    let network = Network::regtest();
    let chain = MockChainSource::new(network);
    let seeded_path = TempWalletPath::create()?;
    let (seeded, seeded_id, _mnemonic) = Wallet::builder(
        network,
        InMemorySealing::new(),
        storage_at(network, &seeded_path),
    )
    .create(&chain, BlockHeight::from(1))
    .await?;
    let ufvk = seeded.export_ufvk(seeded_id).await?;
    drop(seeded);

    let imported_path = TempWalletPath::create()?;
    let (imported, imported_id) =
        Wallet::ufvk_builder(network, ufvk.clone(), storage_at(network, &imported_path))
            .open_or_create_account(&chain, BlockHeight::from(1))
            .await?;
    drop(imported);

    let outcome = Wallet::builder(
        network,
        age_sealing_at(&imported_path),
        storage_at(network, &imported_path),
    )
    .create(&chain, BlockHeight::from(1))
    .await;
    assert!(
        matches!(outcome, Err(WalletError::AccountAlreadyExists)),
        "{:?}",
        outcome.map(|(_, account_id, _)| account_id)
    );
    assert!(
        !imported_path.seed_path().exists(),
        "a refused create must not write a seed file"
    );
    assert!(matches!(
        age_sealing_at(&imported_path).unseal_seed().await,
        Err(SealingError::NoSealedSeed)
    ));

    let (_reopened, reopened_id) =
        Wallet::ufvk_builder(network, ufvk, storage_at(network, &imported_path))
            .open_or_create_account(&chain, BlockHeight::from(1))
            .await?;
    assert_eq!(reopened_id, imported_id);
    Ok(())
}

#[tokio::test]
async fn create_on_a_seeded_account_without_its_seed_seals_nothing() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let chain = MockChainSource::new(network);
    let original_sealing = InMemorySealing::new();
    let (wallet, account_id, _mnemonic) = Wallet::builder(
        network,
        original_sealing.shared_with(),
        storage_at(network, &temp),
    )
    .create(&chain, BlockHeight::from(1))
    .await?;
    drop(wallet);

    let empty_sealing = InMemorySealing::new();
    let outcome = Wallet::builder(
        network,
        empty_sealing.shared_with(),
        storage_at(network, &temp),
    )
    .create(&chain, BlockHeight::from(1))
    .await;
    assert!(
        matches!(outcome, Err(WalletError::AccountAlreadyExists)),
        "{:?}",
        outcome.map(|(_, account_id, _)| account_id)
    );
    assert!(matches!(
        empty_sealing.unseal_seed().await,
        Err(SealingError::NoSealedSeed)
    ));

    let (_wallet, reopened_id) =
        Wallet::builder(network, original_sealing, storage_at(network, &temp))
            .open()
            .await?;
    assert_eq!(reopened_id, account_id);
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sealing error: {0}")]
    Sealing(#[from] SealingError),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
}
