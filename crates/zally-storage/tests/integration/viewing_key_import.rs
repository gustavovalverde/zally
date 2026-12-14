//! Imported viewing keys retain their account identity across reopen and rebuild.

use tempfile::TempDir;
use zally_core::{AccountId, Network, TreeStateArtifact};
use zally_keys::{KeyDerivationError, Mnemonic, SeedMaterial, Ufvk, ViewingKeyError, derive_ufvk};
use zally_storage::{AccountKind, Sqlite, SqliteOptions, StorageError, WalletStorage};
use zcash_address::unified::{Encoding, Fvk, MetadataItem, Revision, Uitem};
use zcash_keys::address::UnifiedAddress;
use zcash_keys::keys::{AddressGenerationError, UnifiedAddressRequest};
use zcash_protocol::consensus::NetworkType;
use zip32::DiversifierIndex;

use crate::scan_artifact;

fn open_storage(temp: &TempDir, name: &str) -> Sqlite {
    Sqlite::new(SqliteOptions::for_network(
        Network::regtest(),
        temp.path().join(name),
    ))
}

fn genesis_chain_state() -> TreeStateArtifact {
    scan_artifact::genesis_tree_state(Network::regtest(), 0, [0; 32])
}

fn fresh_seed() -> SeedMaterial {
    SeedMaterial::from_mnemonic(&Mnemonic::generate(), "")
}

fn ufvk_for(network: Network, seed: &SeedMaterial) -> Result<Ufvk, TestError> {
    Ok(Ufvk::new(
        network,
        derive_ufvk(network, seed, zip32::AccountId::ZERO)?,
    )?)
}

/// Issues the next shielded address with the diversifier index the wallet recorded for it.
async fn issue_shielded_address(
    storage: &Sqlite,
    account_id: AccountId,
) -> Result<(UnifiedAddress, DiversifierIndex), TestError> {
    let issued = storage.derive_next_address(account_id).await?;
    let recorded = storage
        .list_exposed_addresses(account_id)
        .await?
        .into_iter()
        .find(|row| row.unified_address == issued)
        .ok_or(TestError::UnrecordedAddress)?;
    Ok((issued, recorded.diversifier_index))
}

/// A regtest UFVK whose expiry metadata leaves it with only a Revision 2 encoding.
fn expiring_ufvk(seed: &SeedMaterial) -> Result<Ufvk, TestError> {
    let ufvk = derive_ufvk(Network::regtest(), seed, zip32::AccountId::ZERO)?;
    let orchard = ufvk.orchard().ok_or(TestError::MissingOrchard)?.to_bytes();
    let container = zcash_address::unified::Ufvk::try_from_items(
        Revision::R2,
        vec![
            Uitem::Data(Fvk::Orchard(orchard)),
            Uitem::Metadata(MetadataItem::ExpiryHeight(1_000_000)),
        ],
    )?;
    Ok(Ufvk::decode(
        Network::regtest(),
        &container.encode(&NetworkType::Regtest),
    )?)
}

#[tokio::test]
async fn imported_ufvk_keeps_the_seed_identity_in_a_separate_database() -> Result<(), TestError> {
    let temp = TempDir::new()?;
    let seed = fresh_seed();

    let seeded = open_storage(&temp, "seeded.db");
    seeded.open_or_create().await?;
    let seeded_id = seeded
        .create_account_for_seed(&seed, genesis_chain_state())
        .await?;
    let exported = seeded.get_account_ufvk(seeded_id).await?;

    let imported = open_storage(&temp, "imported.db");
    imported.open_or_create().await?;
    assert_eq!(imported.find_account_for_ufvk(&exported).await?, None);
    let imported_id = imported
        .create_account_for_ufvk(&exported, genesis_chain_state())
        .await?;
    assert_eq!(
        imported_id, seeded_id,
        "the imported account must keep the identity of the key it was exported from"
    );
    assert_eq!(
        imported.find_account_for_ufvk(&exported).await?,
        Some(imported_id)
    );
    let imported_key = imported.get_account_ufvk(imported_id).await?;
    assert_eq!(imported_key, exported);
    let seed_key = ufvk_for(Network::regtest(), &seed)?;
    let params = Network::regtest().to_parameters();
    for (issued, index) in [
        issue_shielded_address(&imported, imported_id).await?,
        issue_shielded_address(&seeded, seeded_id).await?,
    ] {
        for (label, key) in [
            ("original seed", &seed_key),
            ("seeded account", &exported),
            ("imported account", &imported_key),
        ] {
            let expected = key
                .as_unified_full_viewing_key()
                .address(index, UnifiedAddressRequest::SHIELDED)?;
            assert_eq!(
                issued.encode(&params),
                expected.encode(&params),
                "the {label} key must yield each issued address at its recorded diversifier index"
            );
        }
    }
    drop(imported);

    let reopened = open_storage(&temp, "imported.db");
    reopened.open_or_create().await?;
    assert_eq!(
        reopened.find_account_for_ufvk(&exported).await?,
        Some(seeded_id)
    );
    let second_import = reopened
        .create_account_for_ufvk(&exported, genesis_chain_state())
        .await;
    assert!(
        matches!(second_import, Err(StorageError::AccountAlreadyExists)),
        "importing the same key twice must not add or upgrade an account: {second_import:?}"
    );
    Ok(())
}

#[tokio::test]
async fn one_matching_component_is_a_different_account() -> Result<(), TestError> {
    let network = Network::regtest();
    let seed = fresh_seed();
    let full = ufvk_for(network, &seed)?;
    let orchard = full
        .as_unified_full_viewing_key()
        .orchard()
        .ok_or(TestError::MissingOrchard)?;
    let subset = zcash_address::unified::Ufvk::try_from_items(
        Revision::R0,
        vec![Uitem::Data(Fvk::Orchard(orchard.to_bytes()))],
    )?;
    let partial = Ufvk::decode(network, &subset.encode(&NetworkType::Regtest))?;
    let temp = TempDir::new()?;
    let storage = open_storage(&temp, "orchard.db");
    storage.open_or_create().await?;
    let imported = storage
        .create_account_for_ufvk(&partial, genesis_chain_state())
        .await?;
    assert_eq!(storage.find_account_for_seed(&seed).await?, None);
    assert_eq!(storage.find_account_for_ufvk(&full).await?, None);
    assert_eq!(
        storage.find_account_for_ufvk(&partial).await?,
        Some(imported)
    );
    Ok(())
}

#[tokio::test]
async fn account_kind_mismatches_are_refused_without_mutation() -> Result<(), TestError> {
    let temp = TempDir::new()?;
    let seed = fresh_seed();
    let ufvk = ufvk_for(Network::regtest(), &seed)?;

    let imported = open_storage(&temp, "imported.db");
    imported.open_or_create().await?;
    let imported_id = imported
        .create_account_for_ufvk(&ufvk, genesis_chain_state())
        .await?;
    let seed_lookup = imported.find_account_for_seed(&seed).await;
    assert!(
        matches!(
            seed_lookup,
            Err(StorageError::AccountKindMismatch {
                stored: AccountKind::UfvkImported,
                requested: AccountKind::SeedDerived,
            })
        ),
        "a seed must not claim an imported account: {seed_lookup:?}"
    );
    let seed_create = imported
        .create_account_for_seed(&seed, genesis_chain_state())
        .await;
    assert!(
        matches!(seed_create, Err(StorageError::AccountAlreadyExists)),
        "a seed must not upgrade an imported account: {seed_create:?}"
    );
    assert_eq!(
        imported.find_account_for_ufvk(&ufvk).await?,
        Some(imported_id)
    );

    let seeded = open_storage(&temp, "seeded.db");
    seeded.open_or_create().await?;
    let seeded_id = seeded
        .create_account_for_seed(&seed, genesis_chain_state())
        .await?;
    let ufvk_lookup = seeded.find_account_for_ufvk(&ufvk).await;
    assert!(
        matches!(
            ufvk_lookup,
            Err(StorageError::AccountKindMismatch {
                stored: AccountKind::SeedDerived,
                requested: AccountKind::UfvkImported,
            })
        ),
        "a UFVK must not claim a seed-derived account: {ufvk_lookup:?}"
    );
    let ufvk_rebuild = seeded
        .recreate_with_ufvk_account(&ufvk, genesis_chain_state())
        .await;
    assert!(
        matches!(
            ufvk_rebuild,
            Err(StorageError::AccountKindMismatch {
                stored: AccountKind::SeedDerived,
                requested: AccountKind::UfvkImported,
            })
        ),
        "a UFVK rebuild must not replace a seed-derived account: {ufvk_rebuild:?}"
    );
    assert_eq!(seeded.find_account_for_seed(&seed).await?, Some(seeded_id));
    Ok(())
}

#[tokio::test]
async fn a_different_ufvk_never_replaces_the_account() -> Result<(), TestError> {
    let temp = TempDir::new()?;
    let ufvk = ufvk_for(Network::regtest(), &fresh_seed())?;
    let other = ufvk_for(Network::regtest(), &fresh_seed())?;

    let storage = open_storage(&temp, "imported.db");
    storage.open_or_create().await?;
    let account_id = storage
        .create_account_for_ufvk(&ufvk, genesis_chain_state())
        .await?;

    assert_eq!(storage.find_account_for_ufvk(&other).await?, None);
    let create = storage
        .create_account_for_ufvk(&other, genesis_chain_state())
        .await;
    assert!(
        matches!(create, Err(StorageError::AccountAlreadyExists)),
        "{create:?}"
    );
    let rebuild = storage
        .recreate_with_ufvk_account(&other, genesis_chain_state())
        .await;
    assert!(
        matches!(rebuild, Err(StorageError::AccountAlreadyExists)),
        "{rebuild:?}"
    );
    assert_eq!(
        storage.find_account_for_ufvk(&ufvk).await?,
        Some(account_id)
    );
    assert_eq!(storage.get_account_ufvk(account_id).await?, ufvk);
    Ok(())
}

#[tokio::test]
async fn wrong_network_and_unrepresentable_keys_leave_the_database_empty() -> Result<(), TestError>
{
    let temp = TempDir::new()?;
    let seed = fresh_seed();
    let storage = open_storage(&temp, "imported.db");
    storage.open_or_create().await?;

    let testnet_ufvk = ufvk_for(Network::Testnet, &seed)?;
    for outcome in [
        storage
            .find_account_for_ufvk(&testnet_ufvk)
            .await
            .map(|_| ()),
        storage
            .create_account_for_ufvk(&testnet_ufvk, genesis_chain_state())
            .await
            .map(|_| ()),
        storage
            .recreate_with_ufvk_account(&testnet_ufvk, genesis_chain_state())
            .await
            .map(|_| ()),
    ] {
        assert!(
            matches!(
                outcome,
                Err(StorageError::NetworkMismatch {
                    storage: Network::Regtest(_),
                    requested: Network::Testnet,
                })
            ),
            "{outcome:?}"
        );
    }

    let expiring = expiring_ufvk(&seed)?;
    let lookup = storage.find_account_for_ufvk(&expiring).await;
    assert!(
        matches!(lookup, Err(StorageError::KeyDerivationFailed { .. })),
        "{lookup:?}"
    );
    let create = storage
        .create_account_for_ufvk(&expiring, genesis_chain_state())
        .await;
    assert!(
        matches!(create, Err(StorageError::KeyDerivationFailed { .. })),
        "a key without a Revision 0 identity must be refused before import: {create:?}"
    );

    let ufvk = ufvk_for(Network::regtest(), &seed)?;
    let account_id = storage
        .create_account_for_ufvk(&ufvk, genesis_chain_state())
        .await?;
    assert_eq!(storage.get_account_ufvk(account_id).await?, ufvk);
    Ok(())
}

#[tokio::test]
async fn rebuild_keeps_the_imported_identity() -> Result<(), TestError> {
    let temp = TempDir::new()?;
    let ufvk = ufvk_for(Network::regtest(), &fresh_seed())?;
    let storage = open_storage(&temp, "imported.db");
    storage.open_or_create().await?;
    let account_id = storage
        .create_account_for_ufvk(&ufvk, genesis_chain_state())
        .await?;

    let rebuilt_id = storage
        .recreate_with_ufvk_account(&ufvk, genesis_chain_state())
        .await?;
    assert_eq!(rebuilt_id, account_id);
    assert_eq!(
        storage.find_account_for_ufvk(&ufvk).await?,
        Some(account_id)
    );
    assert!(storage.derive_next_address(account_id).await.is_ok());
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
    #[error(transparent)]
    Container(#[from] zcash_address::unified::ParseError),
    #[error(transparent)]
    AddressGeneration(#[from] AddressGenerationError),
    #[error("derived UFVK has no Orchard component")]
    MissingOrchard,
    #[error("the issued address is missing from the exposed address list")]
    UnrecordedAddress,
}
