//! A wallet opened from a funded account's exported UFVK tracks that account without a seed.
//!
//! The seed-free wallet keeps its own database on the funded wallet's mock chain. It names
//! the account as the seeded wallet does, reports the same receives and balance, follows a
//! reorg through the sync driver, and survives a reopen and a rebuild at its birthday. Every
//! call that needs the spending key fails before it submits or binds anything, and no
//! mismatched key, network, or account is ever opened or replaced. The PCZT path with an
//! external signer is covered with the Ironwood fixture in `upgrade_pczt_round_trip`.

use zally_chain::ChainSourceError;
use zally_core::{AccountId, BlockHeight, IdempotencyKey, Network, PaymentRecipient, Zatoshis};
use zally_keys::{Mnemonic, SeedMaterial, SeedSealing as _, Ufvk, derive_ufvk};
use zally_storage::{Sqlite, SqliteOptions, WalletStorage};
use zally_testkit::{InMemorySealing, MockChainSource, TempWalletPath};
use zally_wallet::{
    AccountKind, Capability, ExportPaymentDisclosurePlan, ParsedPayment, PaymentDisclosureProfile,
    PaymentRequest, SealingCapability, SendPaymentPlan, SendPaymentRequestPlan,
    ShieldTransparentPlan, SyncDriverPhase, SyncHandle, Wallet, WalletError, WalletEvent,
};

use super::reorg_fixtures::{
    EventLog, FixtureError, FundedChain, PRE_FUNDING_TIP_HEIGHT, SPEND_TIP_HEIGHT,
    TEX_RECIPIENT_HASH, chain_wallet, fast_driver_options, funded_chain, start_driver, sync_to_tip,
    transaction_id_submitter, wait_for_driver,
};

/// A seed-free wallet over its own database, tracking a funded wallet's exported UFVK.
struct UfvkReplica {
    temp: TempWalletPath,
    ufvk: Ufvk,
    storage: Sqlite,
    wallet: Wallet,
    account_id: AccountId,
}

async fn open_replica(
    network: Network,
    temp: &TempWalletPath,
    ufvk: Ufvk,
    chain: &MockChainSource,
) -> Result<(Sqlite, Wallet, AccountId), FixtureError> {
    let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
    let (wallet, account_id) = Wallet::ufvk_builder(network, ufvk, storage.clone())
        .open_or_create_account(chain, BlockHeight::from(1))
        .await?;
    Ok((storage, wallet, account_id))
}

async fn ufvk_replica(funded: &FundedChain) -> Result<UfvkReplica, FixtureError> {
    let base = &funded.base;
    let ufvk = base.wallet.export_ufvk(base.account_id).await?;
    let temp = TempWalletPath::create()?;
    let (storage, wallet, account_id) =
        open_replica(base.network, &temp, ufvk.clone(), base.chain.as_ref()).await?;
    Ok(UfvkReplica {
        temp,
        ufvk,
        storage,
        wallet,
        account_id,
    })
}

async fn shielded_balance(wallet: &Wallet, account_id: AccountId) -> Result<u64, FixtureError> {
    let balance = wallet.get_account_balance(account_id).await?;
    Ok(balance.shielded_zat().as_u64())
}

fn zatoshis(zat: u64) -> Result<Zatoshis, FixtureError> {
    Zatoshis::try_from(zat).map_err(|_| FixtureError::Fixture("zatoshi value out of range"))
}

fn key(text: &str) -> Result<IdempotencyKey, FixtureError> {
    IdempotencyKey::try_from(text).map_err(|_| FixtureError::Fixture("idempotency key"))
}

fn is_missing_spending_key<T>(outcome: &Result<T, WalletError>, expected: &str) -> bool {
    matches!(outcome, Err(WalletError::SpendingKeyUnavailable { operation }) if *operation == expected)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exported_ufvk_tracks_the_funded_account_and_refuses_local_spending()
-> Result<(), FixtureError> {
    let funded = funded_chain(PRE_FUNDING_TIP_HEIGHT).await?;
    let base = &funded.base;
    base.chain_handle
        .advance_tip(BlockHeight::from(SPEND_TIP_HEIGHT));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    let replica = ufvk_replica(&funded).await?;
    assert_eq!(
        replica.account_id, base.account_id,
        "the seed-free wallet must name the account as the seeded wallet does"
    );

    let capabilities = replica.wallet.capabilities();
    assert_eq!(capabilities.sealing, SealingCapability::NoSeed);
    for local_only in [
        Capability::LocalSpendAuthority,
        Capability::IdempotentSend,
        Capability::Zip311Draft1SaplingDisclosures,
    ] {
        assert!(
            !capabilities.features.contains(&local_only),
            "{local_only:?}"
        );
    }
    for monitoring in [
        Capability::SyncDriver,
        Capability::EventStream,
        Capability::PcztV1AndV2,
    ] {
        assert!(
            capabilities.features.contains(&monitoring),
            "{monitoring:?}"
        );
    }

    sync_to_tip(&replica.wallet, base.chain.as_ref()).await?;
    let funded_balance = shielded_balance(&base.wallet, base.account_id).await?;
    assert!(funded_balance > 0);
    assert_eq!(
        shielded_balance(&replica.wallet, replica.account_id).await?,
        funded_balance
    );
    let receives = replica
        .wallet
        .list_shielded_receives(replica.account_id)
        .await?;
    assert_eq!(
        receives
            .iter()
            .map(|receive| receive.tx_id)
            .collect::<Vec<_>>(),
        vec![funded.shielding_tx_id]
    );
    let address = replica
        .wallet
        .derive_next_address(replica.account_id)
        .await?;
    assert!(address.has_orchard());

    assert_can_preview_without_signing(
        &replica,
        base.network,
        address.encode(&base.network.to_parameters()),
    )
    .await?;
    assert_local_spending_is_refused(&funded, &replica).await
}

async fn assert_can_preview_without_signing(
    replica: &UfvkReplica,
    network: Network,
    encoded: String,
) -> Result<(), FixtureError> {
    use zally_chain::ShieldedPool;
    use zally_wallet::{SendShieldedSweepPlan, ShieldedSweepPlan};

    let recipient = PaymentRecipient::UnifiedAddress { encoded, network };
    let submitter = transaction_id_submitter(network);
    let request_key = key("ufvk-request-0001")?;
    let request = PaymentRequest::from_payments(
        vec![ParsedPayment::new(recipient.clone(), zatoshis(50_000)?)],
        network,
    )?;
    let preview = replica
        .wallet
        .propose_payment_request(replica.account_id, &request)
        .await?;
    assert_eq!(preview.network(), network);
    assert_eq!(preview.total_zat().as_u64(), 50_000);
    let batch = replica
        .wallet
        .send_payment_request(SendPaymentRequestPlan::new(
            replica.account_id,
            request_key.clone(),
            request,
            &submitter,
        ))
        .await;
    assert!(
        is_missing_spending_key(&batch, "send_payment_request"),
        "{batch:?}"
    );

    let sweep = ShieldedSweepPlan::new(replica.account_id, ShieldedPool::Sapling, recipient);
    let quote = replica.wallet.propose_shielded_sweep(&sweep).await?;
    assert_eq!(quote.network(), network);
    let sent = replica
        .wallet
        .send_shielded_sweep(SendShieldedSweepPlan::new(
            quote,
            request_key.clone(),
            &submitter,
        ))
        .await;
    assert!(
        is_missing_spending_key(&sent, "send_shielded_sweep"),
        "{sent:?}"
    );

    assert_eq!(submitter.handle().submission_count(), 0);
    assert_eq!(
        replica
            .storage
            .find_idempotent_submission(&request_key)
            .await?,
        None
    );
    Ok(())
}

/// Sends, shieldings, and disclosures fail before they submit or bind an idempotency key.
async fn assert_local_spending_is_refused(
    funded: &FundedChain,
    replica: &UfvkReplica,
) -> Result<(), FixtureError> {
    let network = funded.base.network;
    let submitter = transaction_id_submitter(network);
    let recipient = PaymentRecipient::TexAddress {
        encoded: zcash_keys::address::Address::Tex(TEX_RECIPIENT_HASH)
            .encode(&network.to_parameters()),
        network,
    };
    let payment_key = key("ufvk-payment-0001")?;
    let payment = || -> Result<SendPaymentPlan<'_>, FixtureError> {
        Ok(SendPaymentPlan::conventional(
            replica.account_id,
            payment_key.clone(),
            recipient.clone(),
            zatoshis(50_000)?,
            &submitter,
        ))
    };
    let sent = replica.wallet.send_payment(payment()?).await;
    assert!(is_missing_spending_key(&sent, "send_payment"), "{sent:?}");
    let expiring = replica
        .wallet
        .send_payment(
            payment()?.with_target_expiry_height(BlockHeight::from(SPEND_TIP_HEIGHT + 40)),
        )
        .await;
    assert!(
        is_missing_spending_key(&expiring, "send_payment"),
        "{expiring:?}"
    );

    let shielding_key = key("ufvk-shielding-0001")?;
    let shielded = replica
        .wallet
        .shield_transparent_funds(ShieldTransparentPlan::new(
            replica.account_id,
            shielding_key.clone(),
            zatoshis(1_000)?,
            &submitter,
        ))
        .await;
    assert!(
        is_missing_spending_key(&shielded, "shield_transparent_funds"),
        "{shielded:?}"
    );

    let disclosed = replica
        .wallet
        .export_payment_disclosure(ExportPaymentDisclosurePlan::new(
            funded.shielding_tx_id,
            recipient,
            zatoshis(50_000)?,
            Vec::new(),
            PaymentDisclosureProfile::Zip311Draft1,
        ))
        .await;
    assert!(
        is_missing_spending_key(&disclosed, "export_payment_disclosure"),
        "{disclosed:?}"
    );

    assert_eq!(submitter.handle().submission_count(), 0);
    for refused_key in [&payment_key, &shielding_key] {
        assert_eq!(
            replica
                .storage
                .find_idempotent_submission(refused_key)
                .await?,
            None,
            "a refused call must not bind its idempotency key"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ufvk_wallet_survives_reopen_and_reset_to_birthday() -> Result<(), FixtureError> {
    let funded = funded_chain(PRE_FUNDING_TIP_HEIGHT).await?;
    let base = &funded.base;
    let UfvkReplica {
        temp,
        ufvk,
        storage,
        wallet,
        account_id,
    } = ufvk_replica(&funded).await?;
    sync_to_tip(&wallet, base.chain.as_ref()).await?;
    let balance = shielded_balance(&wallet, account_id).await?;
    assert!(balance > 0);
    drop(wallet);
    drop(storage);

    let (_storage, reopened, reopened_id) =
        open_replica(base.network, &temp, ufvk, base.chain.as_ref()).await?;
    assert_eq!(reopened_id, account_id);
    assert_eq!(shielded_balance(&reopened, account_id).await?, balance);

    let events = EventLog::record(reopened.observe());
    reopened.reset_to_birthday(base.chain.as_ref()).await?;
    events
        .wait_for(|event| {
            matches!(event, WalletEvent::DerivedStateReset { account_id: reset_id }
                if *reset_id == account_id)
        })
        .await?;
    assert_eq!(shielded_balance(&reopened, account_id).await?, 0);
    sync_to_tip(&reopened, base.chain.as_ref()).await?;
    assert_eq!(
        shielded_balance(&reopened, account_id).await?,
        balance,
        "a rescan from the birthday must find the same notes"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ufvk_wallet_follows_a_reorg_through_the_sync_driver() -> Result<(), FixtureError> {
    let funded = funded_chain(PRE_FUNDING_TIP_HEIGHT).await?;
    let base = &funded.base;
    let replica = ufvk_replica(&funded).await?;
    let events = EventLog::record(replica.wallet.observe());
    let handle = start_driver(&replica.wallet, &base.chain, None, fast_driver_options())?;
    wait_until_scanned_to(&handle, funded.tip_height).await?;
    assert!(shielded_balance(&replica.wallet, replica.account_id).await? > 0);

    let fork_tip_height = funded.tip_height + 1;
    base.chain_handle.trigger_reorg(
        BlockHeight::from(funded.funding_height),
        BlockHeight::from(fork_tip_height),
    );
    events
        .wait_for(|event| {
            matches!(event, WalletEvent::ShieldedReceiveReverted { tx_id, .. }
                if *tx_id == funded.shielding_tx_id)
        })
        .await?;
    wait_until_scanned_to(&handle, fork_tip_height).await?;
    assert_eq!(
        shielded_balance(&replica.wallet, replica.account_id).await?,
        0
    );
    handle.close().await?;
    Ok(())
}

async fn wait_until_scanned_to(handle: &SyncHandle, height: u32) -> Result<(), FixtureError> {
    let mut seen = Vec::new();
    wait_for_driver(handle, &mut seen, |snapshot| {
        snapshot.phase == SyncDriverPhase::Waiting
            && snapshot.scanned_height == Some(BlockHeight::from(height))
    })
    .await?;
    Ok(())
}

fn ufvk_for(network: Network, seed: &SeedMaterial) -> Result<Ufvk, FixtureError> {
    let key = derive_ufvk(network, seed, zip32::AccountId::ZERO)
        .map_err(|_| FixtureError::Fixture("UFVK derivation"))?;
    Ufvk::new(network, key).map_err(|_| FixtureError::Fixture("UFVK encoding"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_network_mismatch_is_refused_before_storage_opens() -> Result<(), FixtureError> {
    let seeded = chain_wallet(10).await?;
    let network = seeded.network;
    let ufvk = seeded.wallet.export_ufvk(seeded.account_id).await?;
    let chain = seeded.chain.as_ref();
    let fresh = TempWalletPath::create()?;
    let storage_on =
        |storage_network| Sqlite::new(SqliteOptions::for_network(storage_network, fresh.db_path()));
    let testnet_chain = MockChainSource::new(Network::Testnet);

    for outcome in [
        Wallet::ufvk_builder(
            network,
            ufvk_for(Network::Testnet, &seeded.seed)?,
            storage_on(network),
        )
        .open_or_create_account(chain, BlockHeight::from(1))
        .await,
        Wallet::ufvk_builder(network, ufvk.clone(), storage_on(network))
            .open_or_create_account(&testnet_chain, BlockHeight::from(1))
            .await,
        Wallet::ufvk_builder(network, ufvk, storage_on(Network::Testnet))
            .open_or_create_account(chain, BlockHeight::from(1))
            .await,
    ] {
        assert!(
            matches!(outcome, Err(WalletError::NetworkMismatch { .. })),
            "{:?}",
            outcome.map(|(_, account_id)| account_id)
        );
    }
    assert!(
        !fresh.db_path().exists(),
        "a network mismatch must be refused before storage is opened"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_account_is_never_opened_or_replaced() -> Result<(), FixtureError> {
    let seeded = chain_wallet(10).await?;
    let network = seeded.network;
    let ufvk = seeded.wallet.export_ufvk(seeded.account_id).await?;
    let chain = seeded.chain.as_ref();

    let on_seeded = Wallet::ufvk_builder(network, ufvk.clone(), seeded.storage.clone())
        .open_or_create_account(chain, BlockHeight::from(1))
        .await;
    assert!(
        matches!(
            on_seeded,
            Err(WalletError::AccountKindMismatch {
                stored: AccountKind::SeedDerived,
                requested: AccountKind::UfvkImported,
            })
        ),
        "{:?}",
        on_seeded.map(|(_, account_id)| account_id)
    );

    let fresh = TempWalletPath::create()?;
    let (imported_storage, _imported, imported_id) =
        open_replica(network, &fresh, ufvk.clone(), chain).await?;
    assert_eq!(imported_id, seeded.account_id);
    let other_seed = SeedMaterial::from_mnemonic(&Mnemonic::generate(), "");
    seeded
        .chain_handle
        .fail_current_epoch_next(1, || ChainSourceError::Unavailable {
            reason: "a different account must be refused without contacting the source".into(),
        });
    let other = Wallet::ufvk_builder(
        network,
        ufvk_for(network, &other_seed)?,
        imported_storage.clone(),
    )
    .open_or_create_account(chain, BlockHeight::from(1))
    .await;
    assert!(
        matches!(other, Err(WalletError::AccountAlreadyExists)),
        "{:?}",
        other.map(|(_, account_id)| account_id)
    );

    let sealing = InMemorySealing::new();
    sealing
        .seal_seed(&seeded.seed)
        .await
        .map_err(|_| FixtureError::Fixture("sealing"))?;
    let seeded_on_imported = Wallet::builder(network, sealing, imported_storage.clone())
        .open()
        .await;
    assert!(
        matches!(
            seeded_on_imported,
            Err(WalletError::AccountKindMismatch {
                stored: AccountKind::UfvkImported,
                requested: AccountKind::SeedDerived,
            })
        ),
        "{:?}",
        seeded_on_imported.map(|(_, account_id)| account_id)
    );
    assert_eq!(
        imported_storage.find_account_for_ufvk(&ufvk).await?,
        Some(imported_id),
        "a refused open must leave the imported account in place"
    );
    Ok(())
}
