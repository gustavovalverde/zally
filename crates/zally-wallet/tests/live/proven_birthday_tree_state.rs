//! Wallet account creation from a birthday tree state proven against a trusted anchor.
//!
//! The wallet builder reads the current epoch, then the tree state at `birthday - 1` pinned
//! to that epoch. A [`ZinderChainSource`] with a history anchor answers that read only with a
//! state its history proof links to the anchor. The test runs against throwaway storage and
//! a freshly generated seed.
//!
//! It reads the same environment as `zally-chain`'s `live::verified_tree_state` test:
//! `ZALLY_TEST_TRUSTED_ANCHOR_HEIGHT`, `ZALLY_TEST_TRUSTED_ANCHOR_HASH`,
//! `ZALLY_TEST_REGTEST_ACTIVATIONS` on Regtest, and the optional
//! `ZALLY_TEST_TREE_STATE_HEIGHT`. The wallet's birthday is one block above that tree-state
//! height, which defaults to two below the anchor so the first scan can also be proven.

use zally_chain::{BlockId, ChainSource, ChainSourceError, ZinderChainSource, ZinderRemoteOptions};
use zally_core::{BlockHash, BlockHeight};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions};
use zally_storage::{CommitmentTreeRoots, Sqlite, SqliteOptions, WalletStorage};
use zally_testkit::{
    LiveTestError, TempWalletPath, block_height_from_env, init, require_live,
    require_trusted_anchor, require_trusted_network, require_zinder_endpoint,
};
use zally_wallet::{Wallet, WalletError};

const TREE_STATE_HEIGHT_ENV: &str = "ZALLY_TEST_TREE_STATE_HEIGHT";

#[tokio::test]
#[ignore = "live test; see CLAUDE.md §Live Node Tests"]
async fn account_starts_from_a_proven_birthday_tree_state() -> Result<(), TestError> {
    let _guard = init();
    require_live()?;
    check_account(false).await
}

#[tokio::test]
#[ignore = "live test; see CLAUDE.md §Live Node Tests"]
async fn account_authenticates_the_birthday_block_before_scanning() -> Result<(), TestError> {
    let _guard = init();
    require_live()?;
    check_account(true).await
}

async fn check_account(is_scan_authenticated: bool) -> Result<(), TestError> {
    let network = require_trusted_network()?;
    let endpoint = require_zinder_endpoint()?;
    let trusted_anchor = require_trusted_anchor()?;
    let birthday_state_height = block_height_from_env(TREE_STATE_HEIGHT_ENV)?
        .unwrap_or_else(|| BlockHeight::from(trusted_anchor.height.as_u32().saturating_sub(2)));
    let birthday = BlockHeight::from(birthday_state_height.as_u32().saturating_add(1));
    assert!(
        birthday < trusted_anchor.height,
        "the anchor must be above the birthday to check the first scan"
    );

    let chain = ZinderChainSource::connect_remote(ZinderRemoteOptions { endpoint, network })?;
    let anchored = |anchor| {
        if is_scan_authenticated {
            chain.clone().with_authenticated_scans(anchor)
        } else {
            chain.clone().with_history_anchor(anchor)
        }
    };
    let birthday_chain = anchored(trusted_anchor)?;
    let temp = TempWalletPath::create()?;
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let builder = || {
        let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
        Wallet::builder(network, sealing, storage.clone())
    };

    for invalid_birthday in [
        trusted_anchor.height,
        BlockHeight::from(trusted_anchor.height.as_u32().saturating_add(1)),
    ] {
        assert!(matches!(
            builder().create(&birthday_chain, invalid_birthday).await,
            Err(WalletError::ChainSource(ChainSourceError::HistoryAnchorNotAbove {
                block_height,
                anchor_height,
            })) if block_height == invalid_birthday && anchor_height == trusted_anchor.height
        ));
    }

    let forged_anchor = forged(trusted_anchor);
    let forged_chain = anchored(forged_anchor)?;
    assert!(matches!(
        builder().create(&forged_chain, birthday).await,
        Err(WalletError::ChainSource(ChainSourceError::HistoryAnchorUnavailable {
            anchor_height,
            anchor_hash,
        })) if anchor_height == forged_anchor.height && anchor_hash == forged_anchor.hash
    ));

    // Earlier refusals left no sealed seed or account.
    let (wallet, _account_id, _mnemonic) = builder().create(&birthday_chain, birthday).await?;
    assert_eq!(storage.account_birthday().await?, birthday);
    drop(wallet);
    let (wallet, _) = builder()
        .open_or_create_account(&birthday_chain, birthday)
        .await?;
    assert!(matches!(
        wallet.sync(&chain).await,
        Err(WalletError::Storage(zally_storage::StorageError::VerifiedBirthdayPending { birthday: h })) if h == birthday
    ));
    check_birthday_scan(&wallet, &birthday_chain, &storage, birthday, trusted_anchor).await?;

    wallet.reset_to_birthday(&birthday_chain).await?;
    assert_eq!(storage.account_birthday().await?, birthday);
    check_birthday_scan(&wallet, &birthday_chain, &storage, birthday, trusted_anchor).await
}

fn forged(trusted_anchor: BlockId) -> BlockId {
    let mut hash = *trusted_anchor.hash.as_bytes();
    hash[0] ^= 0x01;
    BlockId {
        height: trusted_anchor.height,
        hash: BlockHash::from_bytes(hash),
    }
}

// librustzcash installs the prior frontier when the first range is scanned.
// Account creation alone records the birthday and tree sizes.
async fn check_birthday_scan(
    wallet: &Wallet,
    chain: &ZinderChainSource,
    storage: &Sqlite,
    birthday: BlockHeight,
    trusted_anchor: BlockId,
) -> Result<(), TestError> {
    assert_eq!(chain.history_anchor(), Some(trusted_anchor));
    for refused in [
        wallet.sync(chain).await,
        wallet.scan_queued_range(chain).await,
    ] {
        assert!(matches!(
            refused,
            Err(WalletError::Storage(zally_storage::StorageError::VerifiedBirthdayPending { birthday: h })) if h == birthday
        ));
    }
    let outcome = wallet
        .scan_pending_birthday(chain)
        .await?
        .ok_or(TestError::NoBirthdayScan)?;
    assert!(wallet.scan_pending_birthday(chain).await?.is_none());
    assert!(matches!(
        wallet.sync(chain).await,
        Err(WalletError::ChainSource(
            ChainSourceError::HistoryAnchorNotAbove { .. }
        ))
    ));
    assert_eq!(outcome.scanned_from_height, birthday);
    assert_eq!(outcome.scanned_to_height, birthday);
    assert_eq!(outcome.block_count, 1);
    let proven_state = chain
        .verified_tree_state_at(birthday, trusted_anchor)
        .await?;
    assert_eq!(
        storage.find_scanned_block_hash(birthday).await?,
        Some(proven_state.block_hash)
    );
    // Inactive pools have no bytes. An empty commitment tree encodes two
    // absent leaves and a zero-length vector of parents.
    let empty = |frontier: &[u8]| matches!(frontier, [] | [0, 0, 0]);
    let sapling_empty = empty(&proven_state.sapling_final_state_bytes);
    let orchard_empty = empty(&proven_state.orchard_final_state_bytes);
    let ironwood_empty = empty(&proven_state.ironwood_final_state_bytes);
    let mut roots = storage.tree_state_roots(proven_state).await?;
    if sapling_empty {
        roots.sapling = None;
    }
    if orchard_empty {
        roots.orchard = None;
    }
    if ironwood_empty {
        roots.ironwood = None;
    }
    require_matching_roots(storage.commitment_tree_roots().await?, roots)
}

/// A nonempty frontier must produce a checkpoint in the wallet.
fn require_matching_roots(
    wallet: CommitmentTreeRoots,
    proven: CommitmentTreeRoots,
) -> Result<(), TestError> {
    let pools = [
        ("sapling", wallet.sapling, proven.sapling),
        ("orchard", wallet.orchard, proven.orchard),
        ("ironwood", wallet.ironwood, proven.ironwood),
    ];
    let mut matched_pools = 0_u32;
    for (pool, wallet_root, proven_root) in pools {
        if wallet_root != proven_root {
            return Err(TestError::RootMismatch { pool });
        }
        if let Some(wallet_root) = wallet_root {
            matched_pools += 1;
            tracing::info!(
                target: "zally::live",
                event = "proven_birthday_root_matched",
                pool,
                root = %hex::encode(wallet_root),
                "account tree starts at the proven root"
            );
        }
    }
    if matched_pools == 0 {
        tracing::warn!(
            target: "zally::live",
            event = "proven_birthday_roots_empty",
            "no shielded pool held commitments at the birthday, so no root was compared"
        );
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("live gate error: {0}")]
    Live(#[from] LiveTestError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
    #[error("chain source error: {0}")]
    Chain(#[from] ChainSourceError),
    #[error("storage error: {0}")]
    Storage(#[from] zally_storage::StorageError),
    #[error("account setup left no birthday to verify")]
    NoBirthdayScan,
    #[error("{pool} root of the new account differs from the proven tree state")]
    RootMismatch { pool: &'static str },
}
