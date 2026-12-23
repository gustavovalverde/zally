//! `Wallet::observe_pending_receives` reports unmined shielded payments to an account.
//!
//! Payers broadcast real encrypted notes to the account's external Sapling, Orchard, and
//! Ironwood receivers, next to change paid to its internal receivers, a payment the account
//! sends, and payments to another wallet. The mock mempool serves them in snapshot pages and
//! cursor-bound events. Proofs and signatures are zeros; trial decryption never reads them.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use orchard::builder::{Builder as OrchardBuilder, BundleType as OrchardBundleType};
use orchard::bundle::{Authorized as OrchardAuthorized, BundleVersion, Flags};
use orchard::keys::Scope;
use orchard::primitives::redpallas;
use rand::{SeedableRng, rngs::StdRng};
use sapling::builder::{Builder as SaplingBuilder, BundleType as SaplingBundleType};
use sapling::circuit::{OutputParameters, SpendParameters};
use sapling::note_encryption::Zip212Enforcement;
use sapling::zip32::DiversifiableFullViewingKey;
use zally_chain::{
    BlockId, ChainSourceError, MempoolEventStreamStart, MempoolEvictionReason, MempoolSource,
    MempoolTransaction, ShieldedPool,
};
use zally_core::{AccountId, BlockHash, BlockHeight, Network, TransparentGapLimit, TxId};
use zally_testkit::MockChainSource;
use zally_wallet::{
    AccountBalance, MempoolTransactionDefect, PendingReceiveRemoval, PendingReceiveStream,
    PendingReceiveUpdate, PendingShieldedReceive, RetryPolicy, ShieldedReceiveRecord, WalletError,
    WalletOptions,
};
use zcash_primitives::transaction::{Authorized, Transaction, TransactionData, TxVersion};
use zcash_protocol::consensus::{BlockHeight as UpstreamBlockHeight, BranchId};
use zcash_protocol::value::{ZatBalance, Zatoshis};
use zcash_transparent::bundle::{
    Authorized as TransparentAuthorized, Bundle as TransparentBundle, OutPoint, TxIn,
};

use super::ironwood_note_fixtures::regtest_with_nu8_at;
use super::reorg_fixtures::{
    ChainWallet, FixtureError, chain_wallet, chain_wallet_on, sync_to_tip,
};

const TIP_HEIGHT: u32 = 10;
const EXPIRY_HEIGHT: u32 = TIP_HEIGHT + 40;
/// Transactions without shielded outputs that push the payments onto a second snapshot page.
const FILLER_TX_COUNT: u32 = 32;
const MAX_SNAPSHOT_PAGE_ENTRY_COUNT: u32 = 32;
const UPDATE_WAIT: Duration = Duration::from_secs(20);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_reports_only_external_receives_across_pages() -> Result<(), TestError> {
    let base = synced_wallet().await?;
    let keys = AccountKeys::export(&base).await?;
    let mixed = payment_tx(
        &keys,
        1,
        &[
            Output::new(ShieldedPool::Sapling, Payee::Account, 40_000),
            Output::new(ShieldedPool::Sapling, Payee::AccountChange, 7_000),
            Output::new(ShieldedPool::Orchard, Payee::Account, 50_000),
            Output::new(ShieldedPool::Orchard, Payee::SentByAccount, 9_000),
            Output::new(ShieldedPool::Orchard, Payee::AccountChange, 8_000),
        ],
    )?;
    let ironwood = payment_tx(
        &keys,
        2,
        &[
            Output::new(ShieldedPool::Ironwood, Payee::Account, 60_000),
            Output::new(ShieldedPool::Ironwood, Payee::AccountChange, 2_000),
            Output::new(ShieldedPool::Sapling, Payee::Foreign, 3_000),
        ],
    )?;
    let foreign = payment_tx(
        &keys,
        3,
        &[
            Output::new(ShieldedPool::Sapling, Payee::Foreign, 5_000),
            Output::new(ShieldedPool::Ironwood, Payee::SentByAccount, 6_000),
            Output::new(ShieldedPool::Ironwood, Payee::Foreign, 4_000),
        ],
    )?;
    for filler_seed in 0..FILLER_TX_COUNT {
        add(&base, &payment_tx(&keys, 100 + filler_seed, &[])?);
    }
    for transaction in [&mixed, &ironwood, &foreign] {
        add(&base, transaction);
    }
    let mined_before = MinedState::read(&base).await?;

    let mut updates = observe(&base).await?;
    let receives = expect_snapshot(next_update(&mut updates).await?)?;
    assert_eq!(receive_keys(&receives), expected_keys(&[&mixed, &ironwood]));
    assert_eq!(
        mixed.expected.len(),
        2,
        "only the external Sapling and Orchard outputs pay"
    );
    assert_reported_by(&base, &receives);

    let requests = base.chain_handle.mempool_snapshot_requests();
    assert_eq!(requests.len(), 2, "the snapshot walk reads both pages");
    assert!(
        requests
            .iter()
            .all(|request| request.max_entry_count().get() <= MAX_SNAPSHOT_PAGE_ENTRY_COUNT),
        "every page request stays within the page bound"
    );
    assert_eq!(MinedState::read(&base).await?, mined_before);
    Ok(())
}

/// ZIP 219 closes Sapling to deposits from NU8, so an NU8 payment pays Ironwood.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nu8_payments_are_reported_in_both_transaction_versions() -> Result<(), TestError> {
    let base = chain_wallet_on(
        regtest_with_nu8_at(1),
        TIP_HEIGHT,
        WalletOptions::default(),
        TransparentGapLimit::DEFAULT,
    )
    .await?;
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    let keys = AccountKeys::export(&base).await?;
    let mut updates = observe(&base).await?;
    assert_eq!(
        expect_snapshot(next_update(&mut updates).await?)?,
        Vec::new()
    );

    for (seed, tx_version) in [(1, TxVersion::V6), (2, TxVersion::V7)] {
        let payment = nu8_payment_tx(
            &keys,
            seed,
            tx_version,
            &[
                Output::new(ShieldedPool::Ironwood, Payee::Account, 60_000),
                Output::new(ShieldedPool::Ironwood, Payee::AccountChange, 2_000),
                Output::new(ShieldedPool::Ironwood, Payee::Foreign, 4_000),
            ],
        )?;
        let header = zally_chain::parse_transaction_header(&payment.raw_tx_bytes)
            .map_err(|_| TestError::Fixture("NU8 payment header"))?;
        assert_eq!(header.version(), tx_version);
        assert_eq!(header.consensus_branch_id(), Some(BranchId::Nu8));
        assert_eq!(payment.expected.len(), 1);
        add(&base, &payment);
        assert_added(next_update(&mut updates).await?, &payment)?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn updates_track_added_invalidated_and_mined_transactions() -> Result<(), TestError> {
    let base = synced_wallet().await?;
    let keys = AccountKeys::export(&base).await?;
    let orchard = payment_tx(
        &keys,
        1,
        &[Output::new(ShieldedPool::Orchard, Payee::Account, 50_000)],
    )?;
    let two_pools = payment_tx(
        &keys,
        2,
        &[
            Output::new(ShieldedPool::Sapling, Payee::Account, 40_000),
            Output::new(ShieldedPool::Ironwood, Payee::Account, 60_000),
        ],
    )?;
    let foreign = payment_tx(
        &keys,
        3,
        &[Output::new(ShieldedPool::Orchard, Payee::Foreign, 5_000)],
    )?;
    let late = payment_tx(
        &keys,
        4,
        &[Output::new(ShieldedPool::Sapling, Payee::Account, 1_000)],
    )?;
    let mined_before = MinedState::read(&base).await?;

    let mut updates = observe(&base).await?;
    assert_eq!(
        expect_snapshot(next_update(&mut updates).await?)?,
        Vec::new()
    );

    add(&base, &orchard);
    assert_added(next_update(&mut updates).await?, &orchard)?;
    add(&base, &foreign);
    add(&base, &orchard);
    base.chain_handle
        .invalidate_mempool_transaction(orchard.tx_id, MempoolEvictionReason::Conflict);
    let invalidated = PendingReceiveRemoval::Invalidated {
        reason: MempoolEvictionReason::Conflict,
    };
    assert_removed(next_update(&mut updates).await?, &orchard, invalidated)?;

    add(&base, &two_pools);
    assert_added(next_update(&mut updates).await?, &two_pools)?;
    base.chain_handle
        .invalidate_mempool_transaction(foreign.tx_id, MempoolEvictionReason::LowFee);
    let mined_block = BlockId {
        height: BlockHeight::from(TIP_HEIGHT + 1),
        hash: BlockHash::from_bytes([0x3c; 32]),
    };
    base.chain_handle
        .mine_mempool_transaction(two_pools.tx_id, mined_block);
    let mined = PendingReceiveRemoval::Mined { mined_block };
    assert_removed(next_update(&mut updates).await?, &two_pools, mined)?;

    let idle = tokio::time::timeout(Duration::from_millis(100), updates.next()).await;
    assert!(idle.is_err(), "an idle observation yields nothing");
    add(&base, &late);
    assert_added(next_update(&mut updates).await?, &late)?;
    base.chain_handle
        .invalidate_mempool_transaction(late.tx_id, MempoolEvictionReason::Unknown);
    assert_removed(
        next_update(&mut updates).await?,
        &late,
        PendingReceiveRemoval::Invalidated {
            reason: MempoolEvictionReason::Unknown,
        },
    )?;
    assert_eq!(MinedState::read(&base).await?, mined_before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_event_stream_resumes_after_the_last_event() -> Result<(), TestError> {
    resume_after_boundary(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_subscription_rotation_needs_no_retry_budget() -> Result<(), TestError> {
    resume_after_boundary(true).await
}

async fn resume_after_boundary(is_clean: bool) -> Result<(), TestError> {
    let base = synced_wallet().await?;
    let keys = AccountKeys::export(&base).await?;
    let first = payment_tx(
        &keys,
        1,
        &[Output::new(ShieldedPool::Orchard, Payee::Account, 50_000)],
    )?;
    let second = payment_tx(
        &keys,
        2,
        &[Output::new(ShieldedPool::Sapling, Payee::Account, 40_000)],
    )?;

    if is_clean {
        base.wallet.set_retry_policy(RetryPolicy::linear(1, 0));
    }
    let mut updates = observe(&base).await?;
    assert_eq!(
        expect_snapshot(next_update(&mut updates).await?)?,
        Vec::new()
    );
    add(&base, &first);
    assert_added(next_update(&mut updates).await?, &first)?;

    if is_clean {
        base.chain_handle.close_mempool_events();
    } else {
        base.chain_handle.interrupt_mempool_events();
    }
    add(&base, &second);
    assert_added(next_update(&mut updates).await?, &second)?;

    assert!(
        matches!(
            base.chain_handle.mempool_subscription_starts().as_slice(),
            [
                MempoolEventStreamStart::EarliestRetained,
                MempoolEventStreamStart::AfterCursor(_)
            ]
        ),
        "the observation resubscribes after the last applied event"
    );
    assert_eq!(
        base.chain_handle.mempool_snapshot_requests().len(),
        1,
        "a resumable interruption reads no new snapshot"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_cursor_replaces_the_snapshot() -> Result<(), TestError> {
    let base = synced_wallet().await?;
    let keys = AccountKeys::export(&base).await?;
    let evicted = payment_tx(
        &keys,
        1,
        &[Output::new(ShieldedPool::Orchard, Payee::Account, 50_000)],
    )?;
    let kept = payment_tx(
        &keys,
        2,
        &[Output::new(ShieldedPool::Sapling, Payee::Account, 40_000)],
    )?;
    let missed = payment_tx(
        &keys,
        3,
        &[Output::new(ShieldedPool::Ironwood, Payee::Account, 60_000)],
    )?;
    add(&base, &evicted);

    let mut updates = observe(&base).await?;
    let receives = expect_snapshot(next_update(&mut updates).await?)?;
    assert_eq!(receive_keys(&receives), expected_keys(&[&evicted]));
    add(&base, &kept);
    assert_added(next_update(&mut updates).await?, &kept)?;

    base.chain_handle.interrupt_mempool_events();
    base.chain_handle
        .invalidate_mempool_transaction(evicted.tx_id, MempoolEvictionReason::Expired);
    add(&base, &missed);
    base.chain_handle
        .expire_mempool_events_through(base.chain_handle.latest_mempool_event_sequence());

    let replacement = expect_snapshot(next_update(&mut updates).await?)?;
    assert_eq!(receive_keys(&replacement), expected_keys(&[&kept, &missed]));
    assert_reported_by(&base, &replacement);
    assert_eq!(base.chain_handle.mempool_snapshot_requests().len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_reads_recover_within_the_retry_policy() -> Result<(), TestError> {
    let base = synced_wallet().await?;
    let keys = AccountKeys::export(&base).await?;
    let payment = payment_tx(
        &keys,
        1,
        &[Output::new(ShieldedPool::Orchard, Payee::Account, 50_000)],
    )?;
    add(&base, &payment);
    base.wallet.set_retry_policy(RetryPolicy::linear(4, 0));
    base.chain_handle
        .fail_mempool_snapshots_next(1, unavailable);
    base.chain_handle
        .fail_mempool_snapshots_next(1, || ChainSourceError::MempoolCursorInvalid);
    base.chain_handle
        .fail_mempool_subscriptions_next(1, || ChainSourceError::MempoolCursorExpired);

    let mut updates = observe(&base).await?;
    let receives = expect_snapshot(next_update(&mut updates).await?)?;
    assert_eq!(receive_keys(&receives), expected_keys(&[&payment]));
    let replacement = expect_snapshot(next_update(&mut updates).await?)?;
    assert_eq!(
        replacement, receives,
        "an expired cursor reads a fresh snapshot"
    );
    assert_eq!(base.chain_handle.mempool_snapshot_requests().len(), 4);

    base.wallet.set_retry_policy(RetryPolicy::linear(2, 0));
    base.chain_handle
        .fail_mempool_snapshots_next(2, unavailable);
    let mut exhausted = observe(&base).await?;
    let error = next_error(&mut exhausted).await?;
    assert!(
        matches!(
            error,
            WalletError::ChainSource(ChainSourceError::Unavailable { .. })
        ),
        "the last failure ends the observation: {error}"
    );
    assert!(
        exhausted.next().await.is_none(),
        "the observation ends after an error"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unverifiable_transactions_end_the_observation() -> Result<(), TestError> {
    let base = synced_wallet().await?;
    let keys = AccountKeys::export(&base).await?;
    let payment = payment_tx(
        &keys,
        1,
        &[Output::new(ShieldedPool::Orchard, Payee::Account, 50_000)],
    )?;
    for (transaction, expected_defect) in unverifiable_transactions(base.network, &payment) {
        for is_live_event in [false, true] {
            let source = Arc::new(MockChainSource::new(base.network));
            source.handle().advance_tip(BlockHeight::from(TIP_HEIGHT));
            let handle = source.handle();
            if !is_live_event {
                handle.add_mempool_transaction(transaction.clone());
            }
            let mut updates = base
                .wallet
                .observe_pending_receives(base.account_id, source)
                .await?;
            if is_live_event {
                assert_eq!(
                    expect_snapshot(next_update(&mut updates).await?)?,
                    Vec::new()
                );
                handle.add_mempool_transaction(transaction.clone());
            }
            let error = next_error(&mut updates).await?;
            match (&error, expected_defect) {
                (WalletError::MempoolTransactionUnverified { tx_id, defect }, Some(expected)) => {
                    assert_eq!(*tx_id, transaction.tx_id());
                    assert_eq!(*defect, expected);
                }
                (
                    WalletError::NetworkMismatch {
                        storage,
                        requested: Network::Testnet,
                    },
                    None,
                ) if *storage == base.network => {}
                _ => return Err(TestError::Unexpected(error)),
            }
            assert!(
                updates.next().await.is_none(),
                "the observation ends after an error"
            );
        }
    }
    Ok(())
}

/// Corruptions of `payment` a source might serve, each with the defect the wallet reports, or
/// `None` for the network mismatch.
fn unverifiable_transactions(
    network: Network,
    payment: &PaymentTx,
) -> Vec<(MempoolTransaction, Option<MempoolTransactionDefect>)> {
    let observed_at_height = BlockHeight::from(TIP_HEIGHT);
    let mut trailing = payment.raw_tx_bytes.clone();
    trailing.push(0);
    vec![
        (
            MempoolTransaction::new(
                Network::Testnet,
                payment.tx_id,
                payment.raw_tx_bytes.clone(),
                observed_at_height,
            ),
            None,
        ),
        (
            MempoolTransaction::new(network, payment.tx_id, vec![0xff; 16], observed_at_height),
            Some(MempoolTransactionDefect::Unparseable),
        ),
        (
            MempoolTransaction::new(
                network,
                TxId::from_bytes([0x11; 32]),
                payment.raw_tx_bytes.clone(),
                observed_at_height,
            ),
            Some(MempoolTransactionDefect::TransactionIdMismatch {
                parsed_tx_id: payment.tx_id,
            }),
        ),
        (
            MempoolTransaction::new(network, payment.tx_id, trailing, observed_at_height),
            Some(MempoolTransactionDefect::TrailingBytes {
                trailing_byte_count: 1,
            }),
        ),
        (
            MempoolTransaction::new(
                network,
                payment.tx_id,
                payment.raw_tx_bytes.clone(),
                BlockHeight::from(u32::MAX),
            ),
            Some(MempoolTransactionDefect::ObservedHeightOutOfRange {
                observed_at_height: BlockHeight::from(u32::MAX),
            }),
        ),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observation_requires_a_known_account_on_the_wallet_network() -> Result<(), TestError> {
    let base = synced_wallet().await?;
    let unknown_account = AccountId::from_uuid(uuid::Uuid::from_bytes([0x5a; 16]));
    let error = observe_error(&base, unknown_account, base.chain.clone()).await?;
    assert!(matches!(error, WalletError::AccountNotFound), "{error}");

    let testnet_source = Arc::new(MockChainSource::new(Network::Testnet));
    let error = observe_error(&base, base.account_id, testnet_source).await?;
    assert!(
        matches!(
            error,
            WalletError::NetworkMismatch { storage, requested: Network::Testnet } if storage == base.network
        ),
        "{error}"
    );
    Ok(())
}

async fn synced_wallet() -> Result<ChainWallet, TestError> {
    let base = chain_wallet(TIP_HEIGHT).await?;
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    base.wallet.set_retry_policy(RetryPolicy::linear(3, 0));
    Ok(base)
}

async fn observe(base: &ChainWallet) -> Result<PendingReceiveStream, TestError> {
    Ok(base
        .wallet
        .observe_pending_receives(base.account_id, base.chain.clone())
        .await?)
}

async fn observe_error(
    base: &ChainWallet,
    account_id: AccountId,
    source: Arc<dyn MempoolSource>,
) -> Result<WalletError, TestError> {
    match base
        .wallet
        .observe_pending_receives(account_id, source)
        .await
    {
        Ok(_) => Err(TestError::Fixture("the observation started")),
        Err(error) => Ok(error),
    }
}

fn add(base: &ChainWallet, transaction: &PaymentTx) {
    base.chain_handle
        .add_mempool_transaction(transaction.mempool_transaction(base.network));
}

fn unavailable() -> ChainSourceError {
    ChainSourceError::Unavailable {
        reason: "injected mempool read failure".to_owned(),
    }
}

async fn next_update(
    updates: &mut PendingReceiveStream,
) -> Result<PendingReceiveUpdate, TestError> {
    match tokio::time::timeout(UPDATE_WAIT, updates.next()).await {
        Ok(Some(update)) => Ok(update?),
        Ok(None) => Err(TestError::Fixture("the observation ended")),
        Err(_) => Err(TestError::Fixture("no update arrived in time")),
    }
}

async fn next_error(updates: &mut PendingReceiveStream) -> Result<WalletError, TestError> {
    match tokio::time::timeout(UPDATE_WAIT, updates.next()).await {
        Ok(Some(Err(error))) => Ok(error),
        Ok(Some(Ok(_))) => Err(TestError::Fixture("the observation yielded an update")),
        Ok(None) => Err(TestError::Fixture("the observation ended without an error")),
        Err(_) => Err(TestError::Fixture("no error arrived in time")),
    }
}

fn expect_snapshot(update: PendingReceiveUpdate) -> Result<Vec<PendingShieldedReceive>, TestError> {
    let PendingReceiveUpdate::Snapshot { receives } = update else {
        return Err(TestError::Fixture("expected a snapshot"));
    };
    Ok(receives)
}

fn assert_added(update: PendingReceiveUpdate, transaction: &PaymentTx) -> Result<(), TestError> {
    let PendingReceiveUpdate::Added { receives } = update else {
        return Err(TestError::Fixture("expected an added transaction"));
    };
    assert_eq!(receive_keys(&receives), expected_keys(&[transaction]));
    Ok(())
}

fn assert_removed(
    update: PendingReceiveUpdate,
    transaction: &PaymentTx,
    expected_removal: PendingReceiveRemoval,
) -> Result<(), TestError> {
    let PendingReceiveUpdate::Removed {
        tx_id,
        receives,
        removal,
    } = update
    else {
        return Err(TestError::Fixture("expected a removed transaction"));
    };
    assert_eq!(tx_id, transaction.tx_id);
    assert_eq!(receive_keys(&receives), expected_keys(&[transaction]));
    assert_eq!(removal, expected_removal);
    Ok(())
}

fn assert_reported_by(base: &ChainWallet, receives: &[PendingShieldedReceive]) {
    for receive in receives {
        assert_eq!(receive.network, base.network);
        assert_eq!(receive.account_id, base.account_id);
        assert_eq!(receive.observed_at_height, BlockHeight::from(TIP_HEIGHT));
    }
}

/// `(transaction, pool, output index, value)` of a receive, in snapshot order.
type ReceiveKey = (TxId, ShieldedPool, u32, u64);

fn receive_keys(receives: &[PendingShieldedReceive]) -> Vec<ReceiveKey> {
    receives
        .iter()
        .map(|receive| {
            (
                receive.tx_id,
                receive.pool,
                receive.output_index,
                receive.amount_zat.as_u64(),
            )
        })
        .collect()
}

fn expected_keys(transactions: &[&PaymentTx]) -> Vec<ReceiveKey> {
    let mut keys: Vec<ReceiveKey> = transactions
        .iter()
        .flat_map(|transaction| {
            transaction
                .expected
                .iter()
                .map(|(pool, output_index, amount_zat)| {
                    (transaction.tx_id, *pool, *output_index, *amount_zat)
                })
        })
        .collect();
    keys.sort_by(|left, right| {
        (left.0.as_bytes(), left.1, left.2).cmp(&(right.0.as_bytes(), right.1, right.2))
    });
    keys
}

/// The account's mined funds, which pending receives must never change.
#[derive(Debug, PartialEq)]
struct MinedState {
    balance: AccountBalance,
    receives: Vec<ShieldedReceiveRecord>,
}

impl MinedState {
    async fn read(base: &ChainWallet) -> Result<Self, TestError> {
        Ok(Self {
            balance: base.wallet.get_account_balance(base.account_id).await?,
            receives: base.wallet.list_shielded_receives(base.account_id).await?,
        })
    }
}

/// The account's viewing keys, read through `Wallet::export_ufvk`, and another wallet's
/// receivers.
struct AccountKeys {
    sapling: DiversifiableFullViewingKey,
    orchard: orchard::keys::FullViewingKey,
    foreign_sapling: sapling::PaymentAddress,
    foreign_orchard: orchard::Address,
}

impl AccountKeys {
    async fn export(base: &ChainWallet) -> Result<Self, TestError> {
        let ufvk = base.wallet.export_ufvk(base.account_id).await?;
        let ufvk = ufvk.as_unified_full_viewing_key();
        let foreign_orchard: Option<orchard::keys::SpendingKey> =
            orchard::keys::SpendingKey::from_bytes([0x42; 32]).into();
        let foreign_orchard = foreign_orchard.ok_or(TestError::Fixture("foreign spending key"))?;
        Ok(Self {
            sapling: ufvk
                .sapling()
                .cloned()
                .ok_or(TestError::Fixture("Sapling viewing key"))?,
            orchard: ufvk
                .orchard()
                .cloned()
                .ok_or(TestError::Fixture("Orchard viewing key"))?,
            foreign_sapling: sapling::zip32::ExtendedSpendingKey::master(&[0x42; 32])
                .ok_or(TestError::Fixture("foreign Sapling key"))?
                .to_diversifiable_full_viewing_key()
                .default_address()
                .1,
            foreign_orchard: orchard::keys::FullViewingKey::from(&foreign_orchard)
                .address_at(0_u32, Scope::External),
        })
    }
}

/// Who a fixture output pays.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Payee {
    /// The account's external receiver: a payment to the account.
    Account,
    /// The account's internal receiver: change.
    AccountChange,
    /// Another wallet, recoverable with the account's outgoing viewing key: a payment the
    /// account sent.
    SentByAccount,
    /// Another wallet, with no key the account holds.
    Foreign,
}

#[derive(Clone, Copy)]
struct Output {
    pool: ShieldedPool,
    payee: Payee,
    amount_zat: u64,
}

impl Output {
    const fn new(pool: ShieldedPool, payee: Payee, amount_zat: u64) -> Self {
        Self {
            pool,
            payee,
            amount_zat,
        }
    }
}

/// `(pool, output index, value)` of an output that pays the account's external receiver.
type ExpectedReceive = (ShieldedPool, u32, u64);

/// A serialized transaction and the receives the account should see in it.
struct PaymentTx {
    tx_id: TxId,
    raw_tx_bytes: Vec<u8>,
    expected: Vec<ExpectedReceive>,
}

impl PaymentTx {
    fn serialize(
        transaction: &Transaction,
        expected: Vec<ExpectedReceive>,
    ) -> Result<Self, TestError> {
        let mut raw_tx_bytes = Vec::new();
        transaction.write(&mut raw_tx_bytes)?;
        Ok(Self {
            tx_id: TxId::from_bytes(*transaction.txid().as_ref()),
            raw_tx_bytes,
            expected,
        })
    }

    fn mempool_transaction(&self, network: Network) -> MempoolTransaction {
        MempoolTransaction::new(
            network,
            self.tx_id,
            self.raw_tx_bytes.clone(),
            BlockHeight::from(TIP_HEIGHT),
        )
    }
}

/// Builds a transaction with `outputs`, randomized by `seed`, which also sets the lock time so
/// transactions without outputs differ.
///
/// NU6.3 and later Orchard bundles disallow cross-address outputs, so a payment into the
/// Orchard pool is a v5 transaction under NU6.2 rules. Every other payment is an NU7 v6
/// transaction.
fn payment_tx(keys: &AccountKeys, seed: u32, outputs: &[Output]) -> Result<PaymentTx, TestError> {
    let mut rng = StdRng::seed_from_u64(u64::from(seed));
    let (sapling_bundle, mut expected) = sapling_bundle(keys, outputs, &mut rng)?;
    let (orchard_bundle, orchard_expected) =
        orchard_family_bundle(keys, outputs, ShieldedPool::Orchard, &mut rng)?;
    let (ironwood_bundle, ironwood_expected) =
        orchard_family_bundle(keys, outputs, ShieldedPool::Ironwood, &mut rng)?;
    expected.extend(orchard_expected);
    expected.extend(ironwood_expected);
    let expiry_height = UpstreamBlockHeight::from_u32(EXPIRY_HEIGHT);
    let transaction = match (orchard_bundle, ironwood_bundle) {
        (Some(_), Some(_)) => {
            return Err(TestError::Fixture(
                "one payment pays both Orchard-family pools",
            ));
        }
        (Some(orchard_bundle), None) => TransactionData::<Authorized>::from_parts(
            TxVersion::V5,
            BranchId::Nu6_2,
            seed,
            expiry_height,
            None,
            None,
            sapling_bundle,
            Some(orchard_bundle),
        )
        .map_err(|_| TestError::Fixture("transaction balance"))?,
        (None, ironwood_bundle) => TransactionData::<Authorized>::from_parts_v6(
            BranchId::Nu7,
            seed,
            expiry_height,
            None,
            sapling_bundle,
            None,
            ironwood_bundle,
        ),
    }
    .freeze()?;
    PaymentTx::serialize(&transaction, expected)
}

/// Builds a version 6 or 7 transaction with Ironwood `outputs` on the NU8 branch, funded by a
/// transparent input.
fn nu8_payment_tx(
    keys: &AccountKeys,
    seed: u32,
    tx_version: TxVersion,
    outputs: &[Output],
) -> Result<PaymentTx, TestError> {
    let mut rng = StdRng::seed_from_u64(u64::from(seed));
    let (ironwood_bundle, expected) =
        orchard_family_bundle(keys, outputs, ShieldedPool::Ironwood, &mut rng)?;
    let expiry_height = UpstreamBlockHeight::from_u32(EXPIRY_HEIGHT);
    let funding_zat = Zatoshis::const_from_u64(1_000_000);
    let funding_input = TxIn::from_parts(
        OutPoint::new([0x77; 32], seed),
        zcash_transparent::address::Script::default(),
        u32::MAX,
    );
    let transparent_bundle = Some(TransparentBundle::from_parts(
        vec![funding_input],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        TransparentAuthorized,
    ));
    let transaction_parts = if tx_version == TxVersion::V7 {
        TransactionData::<Authorized>::from_parts_v7_balanced(
            BranchId::Nu8,
            seed,
            expiry_height,
            funding_zat.into(),
            |_| Some(funding_zat),
            Zatoshis::ZERO,
            transparent_bundle,
            None,
            None,
            ironwood_bundle,
        )
        .map_err(|_| TestError::Fixture("version 7 transaction balance"))?
    } else {
        TransactionData::<Authorized>::from_parts_v6(
            BranchId::Nu8,
            seed,
            expiry_height,
            transparent_bundle,
            None,
            None,
            ironwood_bundle,
        )
    };
    PaymentTx::serialize(&transaction_parts.freeze()?, expected)
}

type SaplingBundle = sapling::Bundle<sapling::bundle::Authorized, ZatBalance>;

fn sapling_bundle(
    keys: &AccountKeys,
    outputs: &[Output],
    rng: &mut StdRng,
) -> Result<(Option<SaplingBundle>, Vec<ExpectedReceive>), TestError> {
    let mut builder = SaplingBuilder::new(
        Zip212Enforcement::On,
        SaplingBundleType::DEFAULT,
        sapling::Anchor::empty_tree(),
    );
    let added: Vec<Output> = outputs
        .iter()
        .copied()
        .filter(|output| output.pool == ShieldedPool::Sapling)
        .collect();
    for output in &added {
        let (ovk, recipient) = match output.payee {
            Payee::Account => (None, keys.sapling.default_address().1),
            Payee::AccountChange => (None, keys.sapling.change_address().1),
            Payee::SentByAccount => (
                Some(keys.sapling.to_ovk(Scope::External)),
                keys.foreign_sapling,
            ),
            Payee::Foreign => (None, keys.foreign_sapling),
        };
        let note_zat = sapling::value::NoteValue::from_raw(output.amount_zat);
        builder
            .add_output(ovk, recipient, note_zat, [0; 512])
            .map_err(|_| TestError::Fixture("Sapling output"))?;
    }
    let Some((bundle, metadata)) = builder
        .build::<SpendParameters, OutputParameters, _, ZatBalance>(&[], &mut *rng)
        .map_err(|_| TestError::Fixture("Sapling bundle"))?
    else {
        return Ok((None, Vec::new()));
    };
    let expected = expected_receives(&added, ShieldedPool::Sapling, |n| metadata.output_index(n))?;
    let bundle = bundle.map_authorization::<(), sapling::bundle::Authorized>(
        (),
        |(), _| [0; 192],
        |(), _| [0; 192],
        |(), _| [0; 64].into(),
        |(), _| sapling::bundle::Authorized {
            binding_sig: [0; 64].into(),
        },
    );
    Ok((Some(bundle), expected))
}

type OrchardFamilyBundle = orchard::Bundle<OrchardAuthorized, ZatBalance>;

fn orchard_family_bundle(
    keys: &AccountKeys,
    outputs: &[Output],
    pool: ShieldedPool,
    rng: &mut StdRng,
) -> Result<(Option<OrchardFamilyBundle>, Vec<ExpectedReceive>), TestError> {
    let bundle_version = if pool == ShieldedPool::Ironwood {
        BundleVersion::ironwood_v3()
    } else {
        BundleVersion::orchard_v2()
    };
    let mut builder = OrchardBuilder::new(
        OrchardBundleType::DEFAULT,
        bundle_version,
        Flags::ENABLED,
        orchard::Anchor::empty_tree(),
    )
    .map_err(|_| TestError::Fixture("Orchard builder"))?;
    let added: Vec<Output> = outputs
        .iter()
        .copied()
        .filter(|output| output.pool == pool)
        .collect();
    for output in &added {
        let (ovk, recipient) = match output.payee {
            Payee::Account => (None, keys.orchard.address_at(0_u32, Scope::External)),
            Payee::AccountChange => (None, keys.orchard.address_at(0_u32, Scope::Internal)),
            Payee::SentByAccount => (
                Some(keys.orchard.to_ovk(Scope::External)),
                keys.foreign_orchard,
            ),
            Payee::Foreign => (None, keys.foreign_orchard),
        };
        let note_zat = orchard::value::NoteValue::from_raw(output.amount_zat);
        builder
            .add_output(ovk, recipient, note_zat, [0; 512])
            .map_err(|_| TestError::Fixture("Orchard output"))?;
    }
    let Some((bundle, metadata)) = builder
        .build::<ZatBalance>(&mut *rng)
        .map_err(|_| TestError::Fixture("Orchard bundle"))?
    else {
        return Ok((None, Vec::new()));
    };
    let expected = expected_receives(&added, pool, |n| metadata.output_action_index(n))?;
    let proof_size = orchard::Proof::expected_proof_size(bundle.actions().len());
    let bundle = bundle.map_authorization(
        &mut (),
        |(), _, _| redpallas::Signature::from([0; 64]),
        |(), _| {
            OrchardAuthorized::from_parts(
                orchard::Proof::new(vec![0; proof_size]),
                redpallas::Signature::from([0; 64]),
            )
        },
    );
    Ok((Some(bundle), expected))
}

fn expected_receives(
    added: &[Output],
    pool: ShieldedPool,
    output_position: impl Fn(usize) -> Option<usize>,
) -> Result<Vec<ExpectedReceive>, TestError> {
    added
        .iter()
        .enumerate()
        .filter(|(_, output)| output.payee == Payee::Account)
        .map(|(added_index, output)| {
            let position =
                output_position(added_index).ok_or(TestError::Fixture("output position"))?;
            let output_index =
                u32::try_from(position).map_err(|_| TestError::Fixture("output index"))?;
            Ok((pool, output_index, output.amount_zat))
        })
        .collect()
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("fixture error: {0}")]
    Fixture(&'static str),
    #[error("unexpected wallet error: {0}")]
    Unexpected(WalletError),
    #[error(transparent)]
    Setup(#[from] FixtureError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
}
