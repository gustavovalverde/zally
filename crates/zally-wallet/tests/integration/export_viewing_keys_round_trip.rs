//! `Wallet::export_ufvk` and `Wallet::export_uivk` return the account's ZIP-316 viewing keys
//! from storage without unsealing the seed, only for the account the identifier names
//! (CORE-4, KEYS-4).

use uuid::Uuid;
use zally_core::{AccountId, BlockHeight, Network};
use zally_keys::{
    AgeFileSealing, AgeFileSealingOptions, KeyDerivationError, SeedMaterial, Ufvk, Uivk,
    ViewingKeyError, derive_ufvk,
};
use zally_storage::{Sqlite, SqliteOptions};
use zally_testkit::{MockChainSource, TempWalletPath};
use zally_wallet::{Wallet, WalletError};

use super::fixtures::{TestWalletFixture, create_test_wallet};

#[tokio::test]
async fn exported_keys_match_the_seed_after_reopen_without_the_seed() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let chain = MockChainSource::new(network);
    let (wallet, account_id, mnemonic) = Wallet::builder(network, sealing, storage)
        .create(&chain, BlockHeight::from(1))
        .await?;
    let seed = SeedMaterial::from_mnemonic(&mnemonic, "");
    let expected_full_key = Ufvk::new(
        network,
        derive_ufvk(network, &seed, zip32::AccountId::ZERO)?,
    )?;
    let expected_incoming_key = expected_full_key.derive_uivk()?;

    assert_eq!(wallet.export_ufvk(account_id).await?, expected_full_key);
    assert_eq!(wallet.export_uivk(account_id).await?, expected_incoming_key);
    drop(wallet);

    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let (wallet, reopened_id) = Wallet::builder(network, sealing, storage).open().await?;
    assert_eq!(reopened_id, account_id);
    std::fs::remove_file(temp.seed_path())?;

    let full_key = wallet.export_ufvk(account_id).await?;
    let incoming_key = wallet.export_uivk(account_id).await?;
    assert_eq!(
        full_key, expected_full_key,
        "export must not need the sealed seed"
    );
    assert_eq!(
        incoming_key, expected_incoming_key,
        "export must not need the sealed seed"
    );
    assert_eq!(full_key.network(), network);
    assert_eq!(incoming_key.network(), network);
    Ok(())
}

#[tokio::test]
async fn exported_keys_decode_only_for_their_network() -> Result<(), TestError> {
    let TestWalletFixture {
        temp: _temp,
        wallet,
        account_id,
    } = create_test_wallet().await?;
    let network = wallet.network();
    let full_key = wallet.export_ufvk(account_id).await?;
    let incoming_key = wallet.export_uivk(account_id).await?;

    assert_eq!(Ufvk::decode(network, &full_key.encode())?, full_key);
    assert_eq!(Uivk::decode(network, &incoming_key.encode())?, incoming_key);
    for requested in [Network::Mainnet, Network::Testnet] {
        assert_eq!(
            Ufvk::decode(requested, &full_key.encode()),
            Err(ViewingKeyError::NetworkMismatch { requested })
        );
        assert_eq!(
            Uivk::decode(requested, &incoming_key.encode()),
            Err(ViewingKeyError::NetworkMismatch { requested })
        );
    }

    let rendered = format!("{full_key:?} {incoming_key:?}");
    assert!(
        !rendered.contains(&full_key.encode()) && !rendered.contains(&incoming_key.encode()),
        "Debug output must not carry key text"
    );
    Ok(())
}

#[tokio::test]
async fn export_refuses_an_identifier_for_another_account() -> Result<(), TestError> {
    let TestWalletFixture {
        temp: _temp,
        wallet,
        account_id: _account_id,
    } = create_test_wallet().await?;
    let stranger = AccountId::from_uuid(Uuid::new_v4());

    let full_key = wallet.export_ufvk(stranger).await;
    assert!(
        matches!(full_key, Err(WalletError::AccountNotFound)),
        "an unknown account has no UFVK: {full_key:?}"
    );
    let incoming_key = wallet.export_uivk(stranger).await;
    assert!(
        matches!(incoming_key, Err(WalletError::AccountNotFound)),
        "an unknown account has no UIVK: {incoming_key:?}"
    );
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Wallet(#[from] WalletError),
    #[error(transparent)]
    Fixture(#[from] super::fixtures::TestWalletError),
    #[error(transparent)]
    Derivation(#[from] KeyDerivationError),
    #[error(transparent)]
    ViewingKey(#[from] ViewingKeyError),
}
