//! Full round-trip via `AgeFileSealing`: create, derive, drop, re-open (CORE-1, CORE-2, CORE-4),
//! and the single writer a wallet database admits (CORE-5).

use zally_chain::{BlockId, ChainSourceError};
use zally_core::{BlockHeight, Network};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions};
use zally_storage::{Sqlite, SqliteOptions, StorageError, WalletStorage};
use zally_testkit::TempWalletPath;
use zally_wallet::{RetryPolicy, Wallet, WalletError};

#[tokio::test]
async fn a_birthday_read_restarts_once_before_the_seed_or_account_changes() -> Result<(), TestError>
{
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let chain = zally_testkit::MockChainSource::new(network);
    let builder = || {
        let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
        let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
        Wallet::builder(network, sealing, storage)
    };
    let handle = chain.handle();
    let tip = BlockHeight::from(30);
    handle.advance_tip(tip);
    let expire = || handle.expire_epoch_on_tree_state_at(BlockHeight::from(4));
    let birthday = BlockHeight::from(5);
    expire();
    assert!(matches!(
        builder().create(&chain, birthday).await,
        Err(WalletError::ChainSource(
            ChainSourceError::ChainEpochPinUnavailable
        ))
    ));
    let chain = chain.with_history_anchor(BlockId {
        height: tip,
        hash: handle.block_hash_at(tip),
    });
    expire();
    expire();
    assert!(matches!(
        builder().create(&chain, birthday).await,
        Err(WalletError::ChainSource(
            ChainSourceError::ChainEpochPinUnavailable
        ))
    ));
    expire();
    let (wallet, _, _) = builder().create(&chain, birthday).await?;
    expire();
    wallet.reset_to_birthday(&chain).await?;
    let pins = handle.artifact_epoch_ids();
    assert_eq!(pins.len(), 7);
    for [first, second] in pins[1..].as_chunks::<2>().0 {
        assert_ne!(first, second);
    }
    wallet.set_retry_policy(RetryPolicy::none());
    expire();
    assert!(matches!(
        wallet.reset_to_birthday(&chain).await,
        Err(WalletError::ChainSource(
            ChainSourceError::ChainEpochPinUnavailable
        ))
    ));
    assert_eq!(handle.artifact_epoch_ids().len(), 8);
    let other = zally_testkit::MockChainSource::new(Network::Testnet);
    assert!(matches!(
        wallet.reset_to_birthday(&other).await,
        Err(WalletError::NetworkMismatch { .. })
    ));
    // A failed reset leaves the original birthday queued.
    let scan = wallet.scan_pending_birthday(&chain).await?;
    assert_eq!(scan.map(|s| s.scanned_to_height), Some(birthday));
    Ok(())
}

#[tokio::test]
async fn anchored_scan_refuses_lagging_or_displaced_views_even_with_no_work()
-> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let chain = zally_testkit::MockChainSource::new(network);
    let tip = BlockHeight::from(30);
    let birthday = BlockHeight::from(5);
    chain.handle().advance_tip(tip);
    let anchor = BlockId {
        height: tip,
        hash: chain.handle().block_hash_at(tip),
    };
    let chain = chain.with_history_anchor(anchor);
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let (wallet, _, _) = Wallet::builder(network, sealing, storage.clone())
        .create(&chain, birthday)
        .await?;
    let lagging = zally_testkit::MockChainSource::new(network).with_history_anchor(anchor);
    lagging.handle().advance_tip(BlockHeight::from(3));
    let displaced = zally_testkit::MockChainSource::new(network).with_history_anchor(anchor);
    displaced.handle().advance_tip(tip);
    displaced.handle().reorg_silently(tip, tip);
    assert_ne!(displaced.handle().block_hash_at(tip), anchor.hash);

    for (view, source) in [("lagging", &lagging), ("displaced", &displaced)] {
        let outcome = wallet.scan_pending_birthday(source).await;
        assert!(
            matches!(
                outcome,
                Err(WalletError::ChainSource(
                    ChainSourceError::HistoryAnchorUnavailable { .. }
                ))
            ),
            "{view} view returned {outcome:?}"
        );
        assert_eq!(
            storage
                .find_highest_scanned_height()
                .await
                .map_err(WalletError::from)?,
            None
        );
    }
    let scan = wallet.scan_pending_birthday(&chain).await?;
    assert_eq!(scan.map(|s| s.scanned_to_height), Some(birthday));
    assert!(matches!(
        wallet.scan_queued_range(&lagging).await,
        Err(WalletError::ChainSource(
            ChainSourceError::HistoryAnchorUnavailable { .. }
        ))
    ));
    Ok(())
}

#[tokio::test]
async fn anchored_scan_retries_the_boundaries_before_advancing_the_queue() -> Result<(), TestError>
{
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let chain = zally_testkit::MockChainSource::new(network);
    let handle = chain.handle();
    let tip = BlockHeight::from(30);
    let birthday = BlockHeight::from(5);
    handle.advance_tip(tip);
    let chain = chain.with_history_anchor(BlockId {
        height: tip,
        hash: handle.block_hash_at(tip),
    });
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let busy = || ChainSourceError::Unavailable {
        reason: "proof reader is busy".into(),
    };
    handle.fail_tree_state_at_next(BlockHeight::from(4), 1, busy);
    let (wallet, _, _) = Wallet::builder(network, sealing, storage.clone())
        .create(&chain, birthday)
        .await?;
    wallet.set_retry_policy(RetryPolicy::linear(2, 0));
    assert_eq!(handle.failures_consumed(), 1);
    handle.fail_tree_state_at_next(birthday, 2, busy);
    assert!(matches!(
        wallet.scan_pending_birthday(&chain).await,
        Err(WalletError::ChainSource(
            ChainSourceError::Unavailable { .. }
        ))
    ));
    assert_eq!(handle.failures_consumed(), 3);
    assert_eq!(
        storage
            .find_scanned_block_hash(birthday)
            .await
            .map_err(WalletError::from)?,
        None
    );

    handle.expire_epoch_on_tree_state_at(birthday);
    let outcome = wallet
        .scan_pending_birthday(&chain)
        .await?
        .ok_or(TestError::BirthdayNotScanned)?;
    assert_eq!(handle.failures_consumed(), 4);
    assert_eq!(outcome.scanned_from_height, birthday);
    assert_eq!(outcome.scanned_to_height, birthday);
    assert_eq!(outcome.block_count, 1);
    assert_eq!(
        storage
            .find_scanned_block_hash(birthday)
            .await
            .map_err(WalletError::from)?,
        Some(handle.block_hash_at(birthday))
    );
    assert!(matches!(
        wallet.sync(&chain).await,
        Err(WalletError::ChainSource(ChainSourceError::HistoryAnchorNotAbove {
            block_height, anchor_height,
        })) if block_height == tip && anchor_height == tip
    ));

    assert_eq!(wallet.scan_queued_range(&chain).await?.block_count, 0);
    Ok(())
}

#[tokio::test]
async fn retry_sees_a_birthday_completed_by_another_caller() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let source = zally_testkit::MockChainSource::new(network);
    let handle = source.handle();
    let tip = BlockHeight::from(30);
    handle.advance_tip(tip);
    let chain = source.with_history_anchor(BlockId {
        height: tip,
        hash: handle.block_hash_at(tip),
    });
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let (wallet, _, _) = Wallet::builder(network, sealing, storage)
        .create(&chain, BlockHeight::from(5))
        .await?;
    wallet.set_retry_policy(RetryPolicy::linear(2, 1));
    handle.fail_current_epoch_next(1, || ChainSourceError::Unavailable {
        reason: "try another epoch".into(),
    });
    let mut retrying = std::pin::pin!(wallet.scan_pending_birthday(&chain));
    // Stop polling the first caller during backoff so the second caller finishes first.
    std::future::poll_fn(|cx| {
        assert!(retrying.as_mut().poll(cx).is_pending());
        if handle.failures_consumed() == 1 {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    assert!(wallet.scan_pending_birthday(&chain).await?.is_some());
    let ordinary = zally_testkit::MockChainSource::new(network);
    ordinary.handle().advance_tip(BlockHeight::from(40));
    // Live sync has recorded the higher tip and queued work beyond the birthday.
    ordinary.handle().expire_epoch_on_next_compact_read();
    wallet.set_retry_policy(RetryPolicy::none());
    assert!(matches!(
        wallet.sync(&ordinary).await,
        Err(WalletError::ChainSource(
            ChainSourceError::ChainEpochPinUnavailable
        ))
    ));
    assert!(retrying.await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_new_anchor_can_finish_setup_only_from_the_recorded_predecessor() -> Result<(), TestError>
{
    let network = Network::regtest();
    let birthday = BlockHeight::from(5);
    let prior = BlockHeight::from(4);
    let tip = BlockHeight::from(30);
    for replaced_from in [birthday, prior] {
        let temp = TempWalletPath::create()?;
        let source = zally_testkit::MockChainSource::new(network);
        let handle = source.handle();
        handle.advance_tip(tip);
        let checkpoint = || BlockId {
            height: tip,
            hash: handle.block_hash_at(tip),
        };
        let original = source.with_history_anchor(checkpoint());
        let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
        let builder = || {
            Wallet::builder(
                network,
                AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path())),
                storage.clone(),
            )
        };
        let (wallet, account, _) = builder().create(&original, birthday).await?;
        drop(wallet);
        handle.reorg_silently(replaced_from, tip);

        let (wallet, reopened) = builder().open().await?;
        assert_eq!(account, reopened);
        assert!(matches!(
            wallet.scan_pending_birthday(&original).await,
            Err(WalletError::ChainSource(
                ChainSourceError::HistoryAnchorUnavailable { .. }
            ))
        ));
        let replacement = original.with_history_anchor(checkpoint());
        if replaced_from == prior {
            assert!(matches!(
                wallet.scan_pending_birthday(&replacement).await,
                Err(WalletError::Storage(StorageError::ScanStateMismatch {
                    field: "prior.block_hash", height, ..
                })) if height == prior
            ));
            assert!(matches!(
                wallet.sync(&zally_testkit::MockChainSource::new(network)).await,
                Err(WalletError::Storage(StorageError::VerifiedBirthdayPending { birthday: pending })) if pending == birthday
            ));
            wallet.reset_to_birthday(&replacement).await?;
        }
        let scanned = wallet.scan_pending_birthday(&replacement).await?;
        assert_eq!(scanned.map(|batch| batch.scanned_to_height), Some(birthday));
        assert_eq!(
            storage
                .find_scanned_block_hash(birthday)
                .await
                .map_err(WalletError::from)?,
            Some(handle.block_hash_at(birthday))
        );
        assert!(wallet.scan_pending_birthday(&replacement).await?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn verified_birthday_survives_reopen_until_it_is_scanned() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let birthday = BlockHeight::from(5);
    let tip = BlockHeight::from(30);
    let source = zally_testkit::MockChainSource::new(network);
    let handle = source.handle();
    handle.advance_tip(tip);
    let anchor = BlockId {
        height: tip,
        hash: handle.block_hash_at(tip),
    };
    let anchored = source.with_history_anchor(anchor);
    let ordinary = zally_testkit::MockChainSource::new(network);
    ordinary.handle().advance_tip(tip);
    let builder = || {
        Wallet::builder(
            network,
            AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path())),
            Sqlite::new(SqliteOptions::for_network(network, temp.db_path())),
        )
    };
    let (wallet, account, _) = builder().create(&anchored, birthday).await?;
    drop(wallet);
    let (wallet, reopened) = builder().open().await?;
    assert_eq!(account, reopened);
    let before_refresh = handle.acquired_epoch_ids();
    for failure in [
        wallet.scan_queued_range(&anchored).await.map(|_| ()),
        wallet.sync(&anchored).await.map(|_| ()),
        wallet.sync(&ordinary).await.map(|_| ()),
        wallet.scan_queued_range(&ordinary).await.map(|_| ()),
        wallet.scan_pending_birthday(&ordinary).await.map(|_| ()),
        wallet.reset_to_birthday(&ordinary).await,
    ] {
        assert!(matches!(failure, Err(WalletError::Storage(
            StorageError::VerifiedBirthdayPending { birthday: h }
        )) if h == birthday));
    }
    assert_eq!(handle.acquired_epoch_ids(), before_refresh);
    assert!(matches!(
        wallet.refresh_transparent_utxos(&anchored).await,
        Err(WalletError::TransparentUtxoRefreshIncomplete { source, .. })
            if matches!(*source, WalletError::Storage(StorageError::VerifiedBirthdayPending { .. }))
    ));
    assert_eq!(handle.acquired_epoch_ids(), before_refresh);
    assert_eq!(ordinary.handle().acquired_epoch_ids(), Vec::<u64>::new());
    drop(wallet);

    let (wallet, same) = builder()
        .open_or_create_account(&anchored, birthday)
        .await?;
    assert_eq!(same, account);
    let scanned = wallet.scan_pending_birthday(&anchored).await?;
    assert_eq!(
        scanned.map(|step| (step.scanned_from_height, step.scanned_to_height)),
        Some((birthday, birthday))
    );
    let reads = handle.acquired_epoch_ids();
    assert!(wallet.scan_pending_birthday(&anchored).await?.is_none());
    assert_eq!(handle.acquired_epoch_ids(), reads);
    assert_eq!(wallet.sync(&ordinary).await?.scanned_to_height, tip);
    drop(wallet);

    let (wallet, _) = builder()
        .open_or_create_account(&anchored, birthday)
        .await?;
    assert!(wallet.scan_pending_birthday(&anchored).await?.is_none());
    assert_eq!(handle.acquired_epoch_ids(), reads);
    wallet.reset_to_birthday(&anchored).await?;
    drop(wallet);
    let (wallet, _) = builder().open().await?;
    assert!(matches!(
        wallet.sync(&ordinary).await,
        Err(WalletError::Storage(
            StorageError::VerifiedBirthdayPending { .. }
        ))
    ));
    assert!(wallet.scan_pending_birthday(&anchored).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn create_then_open_round_trip() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();

    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let chain = zally_testkit::MockChainSource::new(network);
    let (wallet, account_id, _mnemonic) = Wallet::builder(network, sealing, storage)
        .create(&chain, BlockHeight::from(1))
        .await?;
    let params = network.to_parameters();
    let ua_first = wallet
        .derive_next_address(account_id)
        .await?
        .encode(&params);
    drop(wallet);

    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let (wallet, account_id_2) = Wallet::builder(network, sealing, storage).open().await?;
    assert_eq!(account_id, account_id_2);
    let ua_second = wallet
        .derive_next_address(account_id_2)
        .await?
        .encode(&params);

    assert_ne!(
        ua_first, ua_second,
        "ZIP-316: each derive_next_address call must advance the diversifier index"
    );
    drop(wallet);

    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let (wallet, account_id_3) = Wallet::builder(network, sealing, storage).open().await?;
    assert_eq!(account_id, account_id_3);
    let ua_third = wallet
        .derive_next_address(account_id_3)
        .await?
        .encode(&params);
    assert_ne!(
        ua_second, ua_third,
        "diversifier index must continue advancing across opens"
    );
    Ok(())
}

#[tokio::test]
async fn a_second_wallet_cannot_open_a_database_another_wallet_holds() -> Result<(), TestError> {
    let temp = TempWalletPath::create()?;
    let network = Network::regtest();
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let chain = zally_testkit::MockChainSource::new(network);
    let (wallet, _account_id, _mnemonic) = Wallet::builder(network, sealing, storage)
        .create(&chain, BlockHeight::from(1))
        .await?;

    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let second = Wallet::builder(network, sealing, storage).open().await;
    assert!(
        matches!(
            &second,
            Err(WalletError::Storage(StorageError::DatabaseLocked { .. }))
        ),
        "a second writer would bypass the first wallet's per-key send lock: {:?}",
        second.as_ref().err()
    );

    drop(wallet);
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    Wallet::builder(network, sealing, storage).open().await?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("the first scan did not complete the pending birthday")]
    BirthdayNotScanned,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
}
