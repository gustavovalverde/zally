//! External deposit addresses run out at the gap limit, and a payment to one frees room for more
//! only once that payment has 100 confirmations.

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

    let last_issued = issue_until_refused(&storage, account_id).await?;
    let receiver = last_issued
        .transparent()
        .and_then(|receiver| receiver.legacy())
        .ok_or(TestError::Fixture("transparent receiver"))?;
    storage
        .record_transparent_utxos(
            None,
            vec![TransparentUtxoRow::new(
                TxId::from_bytes([0x77; 32]),
                0,
                Zatoshis::try_from(1_000_000_u64).map_err(|_| TestError::Fixture("amount"))?,
                BlockHeight::from(PAID_HEIGHT),
                Script::from(receiver.script()).0.0,
            )],
        )
        .await?;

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

/// Issues every address the window allows and returns the last one.
async fn issue_until_refused(
    storage: &Sqlite,
    account_id: AccountId,
) -> Result<UnifiedAddress, TestError> {
    let mut last_issued = None;
    for _ in 0..=TransparentGapLimit::DEFAULT.external {
        let issued = storage
            .derive_next_address_with_transparent(account_id)
            .await;
        if is_external_gap_limit(&issued) {
            storage.derive_next_address(account_id).await?;
            return last_issued.ok_or(TestError::Fixture("the window issues an address"));
        }
        last_issued = Some(issued?);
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
