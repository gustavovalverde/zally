//! Shared fixture for the reorg and ledger tests.
//!
//! A [`FundedChain`] is a Regtest wallet on the branch-aware mock chain. The wallet shields a
//! transparent UTXO into Sapling through `Wallet::shield_transparent_funds`, so the payment
//! ledger records an idempotency key for it, and the mock mines that transaction a few blocks
//! below the tip. A reorg can then remove a transaction the wallet sent and a note it received
//! together, as a reverted withdrawal and a reverted deposit.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use zally_chain::{ChainSource, ShieldedPool, Submitter, TransparentUtxo};
use zally_core::{
    AccountId, BlockHeight, CompactChainMetadata, CompactSaplingOutput, CompactSaplingSpend,
    CompactTransaction, CompactTransparentInput, CompactTransparentOutput, HoldId, IdempotencyKey,
    Network, PaymentRecipient, TransparentGapLimit, TxId, Zatoshis,
};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions, SeedMaterial, SeedSealing as _};
use zally_storage::{HoldRecord, Sqlite, SqliteOptions, TransparentUtxoRow, WalletStorage};
use zally_testkit::{
    InMemorySealing, MockChainSource, MockChainSourceHandle, MockCommitmentTrees, MockSubmitter,
    TempWalletPath,
};
use zally_wallet::{
    SendOutcome, SendPaymentPlan, ShieldTransparentPlan, SyncDriver, SyncDriverOptions, SyncHandle,
    SyncRecoveryPolicy, SyncSnapshot, Wallet, WalletError, WalletEvent, WalletEventStream,
    WalletOptions,
};
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_transparent::address::Script;
use zcash_transparent::bundle::OutPoint;

/// Funding transaction for the transparent UTXO the wallet shields.
pub(crate) const TRANSPARENT_FUNDING_TX_ID: [u8; 32] = [0x77; 32];
const TRANSPARENT_UTXO_ZAT: u64 = 1_000_000;
pub(crate) const SHIELDING_KEY: &str = "withdrawal-0001";
const HOLD_REQUEST: &str = "hold-request-0001";
/// Key of the shieldings [`try_shielding`] expects the wallet to refuse.
const REFUSED_SHIELDING_KEY: &str = "shield-refused";
/// Tip a wallet that pays a TEX address syncs to before its funding is mined.
pub(crate) const PRE_FUNDING_TIP_HEIGHT: u32 = 110;
/// Tip at which the funded note has the confirmations a TEX payment's first step needs.
pub(crate) const SPEND_TIP_HEIGHT: u32 = PRE_FUNDING_TIP_HEIGHT + 20;
/// Past the ZIP 212 grace window that follows Canopy at height 1, so a PCZT can carry the
/// Sapling outputs that pad a Sapling spend.
pub(crate) const SAPLING_PRE_FUNDING_TIP_HEIGHT: u32 = 32_300;
/// Tip at which the funded Sapling note has the confirmations a payment needs.
pub(crate) const SAPLING_SPEND_TIP_HEIGHT: u32 = SAPLING_PRE_FUNDING_TIP_HEIGHT + 20;
/// Recipient of the TEX payments the tests make.
pub(crate) const TEX_RECIPIENT_HASH: [u8; 20] = [0x5e; 20];
const TEX_PAYMENT_ZAT: u64 = 50_000;

/// Every upgrade through NU7 activates at height 1.
#[allow(
    clippy::expect_used,
    reason = "the activation table is a literal in upgrade order"
)]
pub(crate) fn regtest_with_nu7_from_height_one() -> Network {
    Network::Regtest(
        LocalNetwork::new(&[(zcash_protocol::consensus::NetworkUpgrade::Nu7, 1u32.into())])
            .expect("the Regtest activation table is ordered"),
    )
}

/// A wallet with its storage handle on a mock chain, before any funding.
pub(crate) struct ChainWallet {
    pub temp: TempWalletPath,
    pub wallet: Wallet,
    pub storage: Sqlite,
    pub account_id: AccountId,
    pub chain: Arc<MockChainSource>,
    pub chain_handle: MockChainSourceHandle,
    pub network: Network,
    /// The wallet's seed, for deriving its keys.
    pub seed: SeedMaterial,
}

/// Creates a wallet at birthday 1 on a mock chain whose tip is `tip_height`.
pub(crate) async fn chain_wallet(tip_height: u32) -> Result<ChainWallet, FixtureError> {
    chain_wallet_with_options(tip_height, WalletOptions::default()).await
}

/// Same as [`chain_wallet`], with caller-supplied [`WalletOptions`].
pub(crate) async fn chain_wallet_with_options(
    tip_height: u32,
    options: WalletOptions,
) -> Result<ChainWallet, FixtureError> {
    chain_wallet_with_gap_limit(tip_height, options, TransparentGapLimit::DEFAULT).await
}

/// Same as [`chain_wallet_with_options`], with a caller-supplied transparent gap limit.
pub(crate) async fn chain_wallet_with_gap_limit(
    tip_height: u32,
    options: WalletOptions,
    gap_limit: TransparentGapLimit,
) -> Result<ChainWallet, FixtureError> {
    chain_wallet_on(
        regtest_with_nu7_from_height_one(),
        tip_height,
        options,
        gap_limit,
    )
    .await
}

/// Same as [`chain_wallet_with_gap_limit`], on a caller-supplied network.
pub(crate) async fn chain_wallet_on(
    network: Network,
    tip_height: u32,
    options: WalletOptions,
    gap_limit: TransparentGapLimit,
) -> Result<ChainWallet, FixtureError> {
    chain_wallet_from_birthday(network, 1, tip_height, options, gap_limit).await
}

/// Same as [`chain_wallet_on`], with the account's birthday at `birthday_height`.
pub(crate) async fn chain_wallet_from_birthday(
    network: Network,
    birthday_height: u32,
    tip_height: u32,
    options: WalletOptions,
    gap_limit: TransparentGapLimit,
) -> Result<ChainWallet, FixtureError> {
    let temp = TempWalletPath::create()?;
    let storage = proving_storage(network, &temp, gap_limit)?;
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
    let chain = Arc::new(MockChainSource::new(network));
    let chain_handle = chain.handle();
    chain_handle.advance_tip(BlockHeight::from(tip_height));
    let (wallet, account_id, mnemonic) = Wallet::builder(network, sealing, storage.clone())
        .with_options(options)
        .create(chain.as_ref(), BlockHeight::from(birthday_height))
        .await?;
    Ok(ChainWallet {
        temp,
        wallet,
        storage,
        account_id,
        chain,
        chain_handle,
        network,
        seed: SeedMaterial::from_mnemonic(&mnemonic, ""),
    })
}

/// Restores a wallet from `seed` at `birthday_height`, the way an operator recovers a lost store.
pub(crate) async fn restored_chain_wallet(
    seed: SeedMaterial,
    birthday_height: u32,
    gap_limit: TransparentGapLimit,
    chain: Arc<MockChainSource>,
) -> Result<ChainWallet, FixtureError> {
    let network = chain.network();
    let temp = TempWalletPath::create()?;
    let storage = proving_storage(network, &temp, gap_limit)?;
    let sealing = InMemorySealing::new();
    sealing
        .seal_seed(&seed)
        .await
        .map_err(|_| FixtureError::Fixture("sealing the restored seed"))?;
    let (wallet, account_id) = Wallet::builder(network, sealing, storage.clone())
        .open_or_create_account(chain.as_ref(), BlockHeight::from(birthday_height))
        .await?;
    Ok(ChainWallet {
        temp,
        wallet,
        storage,
        account_id,
        chain_handle: chain.handle(),
        chain,
        network,
        seed,
    })
}

/// Storage in `temp` that can prove Sapling spends and outputs.
fn proving_storage(
    network: Network,
    temp: &TempWalletPath,
    gap_limit: TransparentGapLimit,
) -> Result<Sqlite, FixtureError> {
    let (spend_bytes, output_bytes) = wagyu_zcash_parameters::load_sapling_parameters();
    let spend_path = temp.dir().join(zcash_proofs::SAPLING_SPEND_NAME);
    let output_path = temp.dir().join(zcash_proofs::SAPLING_OUTPUT_NAME);
    std::fs::write(&spend_path, spend_bytes)?;
    std::fs::write(&output_path, output_bytes)?;
    let mut storage_options = SqliteOptions::for_network(network, temp.db_path())
        .with_sapling_proving_parameters(spend_path, output_path);
    storage_options.gap_limit = gap_limit;
    Ok(Sqlite::new(storage_options))
}

/// A [`ChainWallet`] whose shielding transaction the mock mined at `funding_height`.
pub(crate) struct FundedChain {
    pub base: ChainWallet,
    pub submitter: Arc<MockSubmitter>,
    pub shielding: Transaction,
    pub shielding_tx_id: TxId,
    pub shielding_key: IdempotencyKey,
    /// What `Wallet::shield_transparent_funds` returned when it shielded the UTXO.
    pub shielding_outcome: SendOutcome,
    pub funding_height: u32,
    pub tip_height: u32,
}

impl FundedChain {
    /// Compact form of the shielding transaction, as a chain source serves it.
    pub(crate) fn compact_shielding(&self) -> Result<CompactTransaction, FixtureError> {
        compact_transaction(&self.shielding, 1)
    }

    /// Mines the shielding transaction at `height` on the branch that currently holds it.
    pub(crate) fn mine_shielding_at(&self, height: u32) -> Result<(), FixtureError> {
        self.base.chain_handle.mine_transactions(
            BlockHeight::from(height),
            vec![self.compact_shielding()?],
            sapling_trees_after(&[&self.shielding])?,
        );
        Ok(())
    }
}

/// Funds a wallet: syncs `pre_funding_tip` empty blocks, shields a transparent UTXO through
/// the wallet, and mines the shielding transaction at `pre_funding_tip + 1` with the tip two
/// blocks above it.
pub(crate) async fn funded_chain(pre_funding_tip: u32) -> Result<FundedChain, FixtureError> {
    funded_chain_with_gap_limit(pre_funding_tip, TransparentGapLimit::DEFAULT).await
}

/// Same as [`funded_chain`], with a caller-supplied transparent gap limit.
pub(crate) async fn funded_chain_with_gap_limit(
    pre_funding_tip: u32,
    gap_limit: TransparentGapLimit,
) -> Result<FundedChain, FixtureError> {
    funded_chain_worth(pre_funding_tip, gap_limit, TRANSPARENT_UTXO_ZAT).await
}

/// A wallet with one mined Sapling note, funded by a transparent UTXO worth `funding_zat`,
/// submitting without retrying so every submit error reaches the caller.
pub(crate) async fn wallet_with_spendable_note(
    funding_zat: u64,
) -> Result<ChainWallet, FixtureError> {
    let funded = funded_chain_worth(
        PRE_FUNDING_TIP_HEIGHT,
        TransparentGapLimit::DEFAULT,
        funding_zat,
    )
    .await?;
    let base = funded.base;
    base.chain_handle
        .advance_tip(BlockHeight::from(SPEND_TIP_HEIGHT));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    base.wallet
        .set_retry_policy(zally_wallet::RetryPolicy::none());
    Ok(base)
}

/// Same as [`funded_chain_with_gap_limit`], shielding a transparent UTXO worth `funding_zat`.
pub(crate) async fn funded_chain_worth(
    pre_funding_tip: u32,
    gap_limit: TransparentGapLimit,
    funding_zat: u64,
) -> Result<FundedChain, FixtureError> {
    funded_chain_on(
        regtest_with_nu7_from_height_one(),
        pre_funding_tip,
        gap_limit,
        funding_zat,
    )
    .await
}

/// Same as [`funded_chain_worth`], on a caller-supplied network.
pub(crate) async fn funded_chain_on(
    network: Network,
    pre_funding_tip: u32,
    gap_limit: TransparentGapLimit,
    funding_zat: u64,
) -> Result<FundedChain, FixtureError> {
    let base = chain_wallet_on(
        network,
        pre_funding_tip.saturating_sub(100),
        WalletOptions::default(),
        gap_limit,
    )
    .await?;
    fund_chain_wallet(base, pre_funding_tip, 1, funding_zat).await
}

/// Shields a transparent UTXO worth `funding_zat`, mined at `utxo_height`, and mines the
/// shielding transaction at `pre_funding_tip + 1` with the tip two blocks above it.
///
/// `base` is a fresh wallet on a chain whose tip is `pre_funding_tip - 100`.
pub(crate) async fn fund_chain_wallet(
    base: ChainWallet,
    pre_funding_tip: u32,
    utxo_height: u32,
    funding_zat: u64,
) -> Result<FundedChain, FixtureError> {
    // A scan chunk ends at a checkpoint; the one at `pre_funding_tip - 100` anchors the
    // shielding proposal's 100-confirmation policy.
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    base.chain_handle
        .advance_tip(BlockHeight::from(pre_funding_tip));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    record_transparent_utxo_worth(&base, TRANSPARENT_FUNDING_TX_ID, utxo_height, funding_zat)
        .await?;

    let submitter = Arc::new(transaction_id_submitter(base.network));
    let shielding_key = IdempotencyKey::try_from(SHIELDING_KEY.to_owned())
        .map_err(|_| FixtureError::Fixture("idempotency key"))?;
    let outcome = shield_into_sapling(&base, shielding_key.clone(), submitter.as_ref()).await?;
    let raw = submitter
        .handle()
        .submitted_bytes()
        .pop()
        .ok_or(FixtureError::Fixture("the shielding was not submitted"))?;
    let shielding = Transaction::read(raw.as_slice(), BranchId::Nu7)?;
    let shielding_tx_id = TxId::from_bytes(*shielding.txid().as_ref());
    if outcome.tx_id() != shielding_tx_id {
        return Err(FixtureError::Fixture(
            "submitted bytes differ from the outcome",
        ));
    }

    let funding_height = pre_funding_tip + 1;
    let tip_height = funding_height + 2;
    let funded = FundedChain {
        base,
        submitter,
        shielding,
        shielding_tx_id,
        shielding_key,
        shielding_outcome: outcome,
        funding_height,
        tip_height,
    };
    funded.mine_shielding_at(funding_height)?;
    funded
        .base
        .chain_handle
        .advance_tip(BlockHeight::from(tip_height));
    Ok(funded)
}

/// A [`FundedChain`] whose wallet has synced to [`SAPLING_SPEND_TIP_HEIGHT`], so its Sapling
/// note funds a payment.
pub(crate) async fn spendable_sapling_chain() -> Result<FundedChain, FixtureError> {
    let funded = funded_chain(SAPLING_PRE_FUNDING_TIP_HEIGHT).await?;
    let base = &funded.base;
    base.chain_handle
        .advance_tip(BlockHeight::from(SAPLING_SPEND_TIP_HEIGHT));
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    Ok(funded)
}

/// Records a transparent UTXO the wallet owns, created by `funding_tx_id` at height 1.
pub(crate) async fn record_transparent_utxo(
    base: &ChainWallet,
    funding_tx_id: [u8; 32],
) -> Result<(), FixtureError> {
    record_transparent_utxo_at(base, funding_tx_id, 1).await?;
    Ok(())
}

/// Records a transparent UTXO the wallet owns, created by `funding_tx_id` at `mined_height`.
///
/// The output goes to a fresh transparent receiver whose unspent set the mock chain then
/// serves as that one output. Returns the receiver's `scriptPubKey` bytes.
pub(crate) async fn record_transparent_utxo_at(
    base: &ChainWallet,
    funding_tx_id: [u8; 32],
    mined_height: u32,
) -> Result<Vec<u8>, FixtureError> {
    record_transparent_utxo_worth(base, funding_tx_id, mined_height, TRANSPARENT_UTXO_ZAT).await
}

/// Same as [`record_transparent_utxo_at`], for an output worth `funding_zat`.
pub(crate) async fn record_transparent_utxo_worth(
    base: &ChainWallet,
    funding_tx_id: [u8; 32],
    mined_height: u32,
    funding_zat: u64,
) -> Result<Vec<u8>, FixtureError> {
    let utxo = serve_transparent_utxo_worth(base, funding_tx_id, mined_height, funding_zat).await?;
    base.storage
        .record_transparent_utxos(
            None,
            vec![TransparentUtxoRow::new(
                utxo.tx_id,
                utxo.output_index,
                utxo.value_zat,
                utxo.confirmed_at_height,
                utxo.script_pub_key_bytes.clone(),
            )],
        )
        .await?;
    Ok(utxo.script_pub_key_bytes)
}

/// Serves a transparent UTXO at a fresh receiver of the wallet without recording it, so only
/// `Wallet::refresh_transparent_utxos` can find it.
pub(crate) async fn serve_transparent_utxo_worth(
    base: &ChainWallet,
    funding_tx_id: [u8; 32],
    mined_height: u32,
    funding_zat: u64,
) -> Result<TransparentUtxo, FixtureError> {
    let address = base
        .storage
        .derive_next_address_with_transparent(base.account_id)
        .await?;
    let transparent = address.transparent().copied().ok_or(FixtureError::Fixture(
        "derived address has no transparent receiver",
    ))?;
    let script_pub_key_bytes = Script::from(
        transparent
            .legacy()
            .ok_or(FixtureError::Fixture("the receiver is not a legacy one"))?
            .script(),
    )
    .0
    .0;
    let utxo = TransparentUtxo {
        tx_id: TxId::from_bytes(funding_tx_id),
        output_index: 0,
        value_zat: zatoshis(funding_zat)?,
        confirmed_at_height: BlockHeight::from(mined_height),
        script_pub_key_bytes: script_pub_key_bytes.clone(),
    };
    base.chain_handle
        .serve_transparent_utxos(script_pub_key_bytes, vec![utxo.clone()]);
    Ok(utxo)
}

/// Records a hold in the wallet's ledger, as a dispense reservation would.
pub(crate) async fn record_hold(
    storage: &Sqlite,
    account_id: AccountId,
) -> Result<HoldId, FixtureError> {
    let hold_id = HoldId::new();
    storage
        .create_hold(HoldRecord {
            hold_id,
            request_id: IdempotencyKey::try_from(HOLD_REQUEST.to_owned())
                .map_err(|_| FixtureError::Fixture("hold request id"))?,
            idempotency_key: IdempotencyKey::try_from(SHIELDING_KEY.to_owned())
                .map_err(|_| FixtureError::Fixture("hold idempotency key"))?,
            account_id,
            amount_zat: zatoshis(10_000)?,
            spendable_for_check_zat: zatoshis(100_000_000)?,
            locked_notes: Vec::new(),
            reserved_at_ms: 1_700_000_000_000,
        })
        .await?;
    Ok(hold_id)
}

/// A submitter that accepts every transaction and answers with its parsed id.
pub(crate) fn transaction_id_submitter(network: Network) -> MockSubmitter {
    MockSubmitter::accepting(network).with_tx_id_derivation(parsed_transaction_id)
}

/// Shields the wallet's mature transparent funds into Sapling under `key`.
pub(crate) async fn shield_into_sapling(
    base: &ChainWallet,
    key: IdempotencyKey,
    submitter: &dyn Submitter,
) -> Result<SendOutcome, FixtureError> {
    let outcome = base
        .wallet
        .shield_transparent_funds(
            ShieldTransparentPlan::new(base.account_id, key, zatoshis(1_000)?, submitter)
                .with_destination_pool(ShieldedPool::Sapling),
        )
        .await?;
    Ok(outcome)
}

/// Shields with a wallet that has nothing to shield; returns the error that refused it.
pub(crate) async fn try_shielding(base: &ChainWallet) -> Result<WalletError, FixtureError> {
    let submitter = MockSubmitter::accepting(base.network);
    let outcome = base
        .wallet
        .shield_transparent_funds(ShieldTransparentPlan::new(
            base.account_id,
            IdempotencyKey::try_from(REFUSED_SHIELDING_KEY)
                .map_err(|_| FixtureError::Fixture("idempotency key"))?,
            zatoshis(1_000)?,
            &submitter,
        ))
        .await;
    outcome
        .err()
        .ok_or(FixtureError::Fixture("an unfunded wallet cannot shield"))
}

/// Pays the TEX address `recipient_hash` under `key` through `Wallet::send_payment`.
pub(crate) async fn pay_tex(
    base: &ChainWallet,
    key: &str,
    recipient_hash: [u8; 20],
    submitter: &dyn Submitter,
) -> Result<SendOutcome, WalletError> {
    let encoded =
        zcash_keys::address::Address::Tex(recipient_hash).encode(&base.network.to_parameters());
    let invalid = |field: &str| WalletError::PaymentRequestParseFailed {
        reason: field.to_owned(),
    };
    base.wallet
        .send_payment(SendPaymentPlan::conventional(
            base.account_id,
            IdempotencyKey::try_from(key).map_err(|_| invalid("idempotency key"))?,
            PaymentRecipient::TexAddress {
                encoded,
                network: base.network,
            },
            Zatoshis::try_from(TEX_PAYMENT_ZAT).map_err(|_| invalid("amount"))?,
            submitter,
        ))
        .await
}

/// Drives `Wallet::sync` and `Wallet::scan_queued_range` until the wallet reaches the tip.
pub(crate) async fn sync_to_tip(
    wallet: &Wallet,
    chain: &dyn ChainSource,
) -> Result<(), FixtureError> {
    for _ in 0..64 {
        if wallet.sync(chain).await?.block_count == 0 {
            return Ok(());
        }
        while wallet.scan_queued_range(chain).await?.block_count > 0 {}
    }
    Err(FixtureError::Fixture("the wallet never reached the tip"))
}

/// Driver options with fast polling and recovery, and the stall check off.
pub(crate) fn fast_driver_options() -> SyncDriverOptions {
    SyncDriverOptions::default()
        .with_poll_interval_ms(20)
        .with_visible_tip_stall_limit_ms(None)
        .with_recovery_policy(
            SyncRecoveryPolicy::default()
                .with_fault_backoff_initial_ms(10)
                .with_fault_backoff_cap_ms(20)
                .with_park_reprobe_ms(None),
        )
}

/// Starts a driver for `wallet` on `chain`, resubmitting through `submitter` when given.
pub(crate) fn start_driver(
    wallet: &Wallet,
    chain: &Arc<MockChainSource>,
    submitter: Option<&Arc<MockSubmitter>>,
    options: SyncDriverOptions,
) -> Result<SyncHandle, FixtureError> {
    let chain_source: Arc<dyn ChainSource> = Arc::clone(chain) as Arc<dyn ChainSource>;
    let mut driver = SyncDriver::new(wallet.clone(), chain_source, options)?;
    if let Some(submitter) = submitter {
        driver = driver.with_submitter(Arc::clone(submitter) as Arc<dyn zally_chain::Submitter>)?;
    }
    Ok(driver.sync_continuously())
}

/// Longest any reorg test waits for the driver.
const DRIVER_TIMEOUT: Duration = Duration::from_mins(1);

/// Waits until a driver snapshot satisfies `predicate`, recording every snapshot it sees.
pub(crate) async fn wait_for_driver(
    handle: &SyncHandle,
    seen: &mut Vec<SyncSnapshot>,
    mut predicate: impl FnMut(&SyncSnapshot) -> bool,
) -> Result<SyncSnapshot, FixtureError> {
    let mut snapshots = handle.observe_status();
    tokio::time::timeout(DRIVER_TIMEOUT, async {
        while let Some(snapshot) = snapshots.next().await {
            seen.push(snapshot.clone());
            if predicate(&snapshot) {
                return Ok(snapshot);
            }
        }
        Err(FixtureError::Fixture("the snapshot stream closed"))
    })
    .await
    .map_err(|_elapsed| FixtureError::Fixture("timed out waiting for the driver"))?
}

/// Collects wallet events in the background for later assertions.
pub(crate) struct EventLog(Arc<Mutex<Vec<WalletEvent>>>);

impl EventLog {
    pub(crate) fn record(mut events: WalletEventStream) -> Self {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&log);
        drop(tokio::spawn(async move {
            while let Some(event) = events.next().await {
                sink.lock().push(event);
            }
        }));
        Self(log)
    }

    pub(crate) fn snapshot(&self) -> Vec<WalletEvent> {
        self.0.lock().clone()
    }

    /// Waits until a recorded event satisfies `predicate`.
    pub(crate) async fn wait_for(
        &self,
        mut predicate: impl FnMut(&WalletEvent) -> bool,
    ) -> Result<(), FixtureError> {
        tokio::time::timeout(DRIVER_TIMEOUT, async {
            loop {
                if self.0.lock().iter().any(&mut predicate) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_elapsed| FixtureError::Fixture("timed out waiting for a wallet event"))
    }
}

/// Compact form of a transaction that carries Sapling and transparent components only.
pub(crate) fn compact_transaction(
    transaction: &Transaction,
    index: u64,
) -> Result<CompactTransaction, FixtureError> {
    if transaction.orchard_bundle().is_some() || transaction.ironwood_bundle().is_some() {
        return Err(FixtureError::Fixture(
            "the fixture serves Sapling and transparent components only",
        ));
    }
    let (sapling_spends, sapling_outputs) = match transaction.sapling_bundle() {
        Some(bundle) => (
            bundle
                .shielded_spends()
                .iter()
                .map(|spend| CompactSaplingSpend {
                    nullifier_bytes: spend.nullifier().0,
                })
                .collect(),
            bundle
                .shielded_outputs()
                .iter()
                .map(|output| {
                    let ciphertext_bytes: [u8; 52] = output.enc_ciphertext()[..52]
                        .try_into()
                        .map_err(|_| FixtureError::Fixture("Sapling ciphertext is too short"))?;
                    Ok(CompactSaplingOutput {
                        commitment_bytes: output.cmu().to_bytes(),
                        ephemeral_key_bytes: output.ephemeral_key().0,
                        ciphertext_bytes,
                    })
                })
                .collect::<Result<Vec<_>, FixtureError>>()?,
        ),
        None => (Vec::new(), Vec::new()),
    };
    let (transparent_inputs, transparent_outputs) = match transaction.transparent_bundle() {
        Some(bundle) => (
            bundle
                .vin()
                .iter()
                .map(|input| CompactTransparentInput {
                    previous_tx_id: TxId::from_bytes(*input.prevout().hash()),
                    previous_output_index: input.prevout().n(),
                })
                .collect(),
            bundle
                .vout()
                .iter()
                .map(|output| {
                    Ok(CompactTransparentOutput {
                        value_zat: Zatoshis::try_from(output.value().into_u64())
                            .map_err(|_| FixtureError::Fixture("output value out of range"))?,
                        script_pub_key_bytes: output.script_pubkey().0.0.clone(),
                    })
                })
                .collect::<Result<Vec<_>, FixtureError>>()?,
        ),
        None => (Vec::new(), Vec::new()),
    };
    Ok(CompactTransaction {
        index,
        tx_id: TxId::from_bytes(*transaction.txid().as_ref()),
        fee_zat: None,
        sapling_spends,
        sapling_outputs,
        orchard_actions: Vec::new(),
        ironwood_actions: Vec::new(),
        transparent_inputs,
        transparent_outputs,
    })
}

/// Commitment trees after the Sapling outputs of `transactions`, in order, on a chain whose
/// trees were empty before them.
pub(crate) fn sapling_trees_after(
    transactions: &[&Transaction],
) -> Result<MockCommitmentTrees, FixtureError> {
    let mut tree = incrementalmerkletree::frontier::CommitmentTree::<sapling::Node, 32>::empty();
    let mut sapling_commitment_tree_size = 0_u32;
    for output in transactions
        .iter()
        .filter_map(|transaction| transaction.sapling_bundle())
        .flat_map(sapling::Bundle::shielded_outputs)
    {
        tree.append(sapling::Node::from_cmu(output.cmu()))
            .map_err(|()| FixtureError::Fixture("synthetic Sapling tree is full"))?;
        sapling_commitment_tree_size = sapling_commitment_tree_size.saturating_add(1);
    }
    let mut sapling_frontier_bytes = Vec::new();
    zcash_primitives::merkle_tree::write_commitment_tree(&tree, &mut sapling_frontier_bytes)?;
    Ok(MockCommitmentTrees {
        sapling_frontier_bytes,
        orchard_frontier_bytes: vec![0, 0, 0],
        ironwood_frontier_bytes: vec![0, 0, 0],
        chain_metadata: CompactChainMetadata {
            sapling_commitment_tree_size,
            orchard_commitment_tree_size: 0,
            ironwood_commitment_tree_size: 0,
        },
    })
}

/// Fee `transaction` pays, from its inputs and outputs.
///
/// The fee is what its transparent inputs spend, less its transparent outputs, plus the value
/// balance of each shielded bundle. `prevout_zat` gives the amount of the output each
/// transparent input spends.
pub(crate) fn paid_fee_zat(
    transaction: &Transaction,
    prevout_zat: impl Fn(&OutPoint) -> Option<u64>,
) -> Result<u64, FixtureError> {
    let mut balance_zat = 0_i128;
    if let Some(bundle) = transaction.transparent_bundle() {
        for input in bundle.vin() {
            let spent_zat = prevout_zat(input.prevout()).ok_or(FixtureError::Fixture(
                "a transparent input spends an unknown output",
            ))?;
            balance_zat += i128::from(spent_zat);
        }
        for output in bundle.vout() {
            balance_zat -= i128::from(output.value().into_u64());
        }
    }
    if let Some(bundle) = transaction.sapling_bundle() {
        balance_zat += i128::from(i64::from(*bundle.value_balance()));
    }
    if let Some(bundle) = transaction.orchard_bundle() {
        balance_zat += i128::from(i64::from(*bundle.value_balance()));
    }
    if let Some(bundle) = transaction.ironwood_bundle() {
        balance_zat += i128::from(i64::from(*bundle.value_balance()));
    }
    u64::try_from(balance_zat).map_err(|_| FixtureError::Fixture("outputs exceed inputs"))
}

/// Value of the output of `funding` that `outpoint` names, if `outpoint` names one.
pub(crate) fn spent_output_zat(funding: &Transaction, outpoint: &OutPoint) -> Option<u64> {
    if outpoint.hash() != funding.txid().as_ref() {
        return None;
    }
    let index = usize::try_from(outpoint.n()).ok()?;
    funding
        .transparent_bundle()?
        .vout()
        .get(index)
        .map(|output| output.value().into_u64())
}

/// Transaction id of a serialized NU7 transaction, or all zeros when it does not parse.
pub(crate) fn parsed_transaction_id(raw_tx: &[u8]) -> TxId {
    Transaction::read(raw_tx, BranchId::Nu7).map_or(TxId::from_bytes([0; 32]), |transaction| {
        TxId::from_bytes(*transaction.txid().as_ref())
    })
}

fn zatoshis(zat: u64) -> Result<Zatoshis, FixtureError> {
    Zatoshis::try_from(zat).map_err(|_| FixtureError::Fixture("zatoshi value out of range"))
}

/// Error returned by the reorg fixture and the tests built on it.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FixtureError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wallet error: {0}")]
    Wallet(#[from] zally_wallet::WalletError),
    #[error("storage error: {0}")]
    Storage(#[from] zally_storage::StorageError),
    #[error("fixture error: {0}")]
    Fixture(&'static str),
}
