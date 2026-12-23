//! External deposit addresses run out at the gap limit. Only a payment with 100 confirmations to
//! an address issued after the last settled one frees room for more.

use tempfile::TempDir;
use zally_core::{
    AccountId, BlockHeight, FailurePosture, Network, TransparentGapLimit, TxId, Zatoshis,
};
use zally_keys::{SeedMaterial, SeedMaterialError};
use zally_storage::{Sqlite, SqliteOptions, StorageError, TransparentUtxoRow, WalletStorage};
use zcash_keys::address::UnifiedAddress;
use zcash_keys::keys::transparent::window::SETTLEMENT_DEPTH;
use zcash_transparent::address::Script;

use crate::scan_artifact;

const PAID_HEIGHT: u32 = 190;
/// The payment's own block is its first confirmation.
const SETTLED_TIP_HEIGHT: u32 = PAID_HEIGHT + SETTLEMENT_DEPTH - 1;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_frees_deposit_addresses_only_once_it_settles() -> Result<(), TestError> {
    let (_temp, storage, account_id) = wallet_at_the_payment_height().await?;
    let issued = issue_until_refused(&storage, account_id).await?;
    let last_issued = issued
        .last()
        .ok_or(TestError::Fixture("the window issues an address"))?;
    record_payment(&storage, last_issued, [0x77; 32], PAID_HEIGHT).await?;

    storage
        .update_chain_tip(BlockHeight::from(SETTLED_TIP_HEIGHT - 1))
        .await?;
    let unsettled = storage
        .derive_next_address_with_transparent(account_id)
        .await;
    assert!(is_external_gap_limit(&unsettled), "{unsettled:?}");

    storage
        .update_chain_tip(BlockHeight::from(SETTLED_TIP_HEIGHT))
        .await?;
    storage
        .derive_next_address_with_transparent(account_id)
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settled_payment_to_an_address_before_the_last_settled_one_frees_nothing()
-> Result<(), TestError> {
    let (_temp, storage, account_id) = wallet_at_the_payment_height().await?;
    let first_window = issue_until_refused(&storage, account_id).await?;
    let [earliest, .., last_issued] = first_window.as_slice() else {
        return Err(TestError::Fixture("the window issues several addresses"));
    };
    record_payment(&storage, last_issued, [0x77; 32], PAID_HEIGHT).await?;
    storage
        .update_chain_tip(BlockHeight::from(SETTLED_TIP_HEIGHT))
        .await?;
    let second_window = issue_until_refused(&storage, account_id).await?;

    record_payment(&storage, earliest, [0x78; 32], SETTLED_TIP_HEIGHT).await?;
    let later_tip_height = SETTLED_TIP_HEIGHT + SETTLEMENT_DEPTH - 1;
    storage
        .update_chain_tip(BlockHeight::from(later_tip_height))
        .await?;
    let refused = storage
        .derive_next_address_with_transparent(account_id)
        .await;
    assert!(is_external_gap_limit(&refused), "{refused:?}");

    let after_the_last_settled = second_window
        .first()
        .ok_or(TestError::Fixture("the second window issues an address"))?;
    record_payment(
        &storage,
        after_the_last_settled,
        [0x79; 32],
        SETTLED_TIP_HEIGHT,
    )
    .await?;
    storage
        .derive_next_address_with_transparent(account_id)
        .await?;
    Ok(())
}

async fn wallet_at_the_payment_height() -> Result<(TempDir, Sqlite, AccountId), TestError> {
    let network = Network::regtest();
    let temp = TempDir::new()?;
    let mut options = SqliteOptions::for_network(network, temp.path().join("wallet.db"));
    options.gap_limit = TransparentGapLimit::DEFAULT;
    let storage = Sqlite::new(options);
    storage.open_or_create().await?;
    let account_id = storage
        .create_account_for_seed(
            &SeedMaterial::from_raw_bytes(vec![0x5a; 32])?,
            scan_artifact::genesis_tree_state(network, 0, [0; 32]),
        )
        .await?;
    storage
        .update_chain_tip(BlockHeight::from(PAID_HEIGHT))
        .await?;
    Ok((temp, storage, account_id))
}

async fn record_payment(
    storage: &Sqlite,
    address: &UnifiedAddress,
    tx_id_bytes: [u8; 32],
    mined_height: u32,
) -> Result<(), TestError> {
    let receiver = address
        .transparent()
        .and_then(|receiver| receiver.legacy())
        .ok_or(TestError::Fixture("transparent receiver"))?;
    storage
        .record_transparent_utxos(
            None,
            vec![TransparentUtxoRow::new(
                TxId::from_bytes(tx_id_bytes),
                0,
                Zatoshis::try_from(1_000_000_u64).map_err(|_| TestError::Fixture("amount"))?,
                BlockHeight::from(mined_height),
                Script::from(receiver.script()).0.0,
            )],
        )
        .await?;
    Ok(())
}

/// Issues every address the window allows, in order. Shielded addresses stay available.
async fn issue_until_refused(
    storage: &Sqlite,
    account_id: AccountId,
) -> Result<Vec<UnifiedAddress>, TestError> {
    let mut issued_addresses = Vec::new();
    for _ in 0..=TransparentGapLimit::DEFAULT.external {
        let issued = storage
            .derive_next_address_with_transparent(account_id)
            .await;
        if is_external_gap_limit(&issued) {
            storage.derive_next_address(account_id).await?;
            return Ok(issued_addresses);
        }
        issued_addresses.push(issued?);
    }
    Err(TestError::Fixture("the window ends at the gap limit"))
}

fn is_external_gap_limit(outcome: &Result<UnifiedAddress, StorageError>) -> bool {
    matches!(
        outcome,
        Err(error @ StorageError::TransparentGapLimitReached { scope: "external", .. })
            if error.posture() == FailurePosture::NotRetryable
    )
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("seed error: {0}")]
    Seed(#[from] SeedMaterialError),
    #[error("fixture: {0}")]
    Fixture(&'static str),
}
