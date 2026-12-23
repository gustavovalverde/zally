//! A restored wallet finds a transparent UTXO that follows a long run of spent addresses.
//!
//! The wallet's seed received and then spent funds at external transparent addresses
//! `0..used`, consecutively, so no run of unused addresses ever reached the gap limit. One
//! output at address `used` is still unspent. A wallet restored from that seed starts with the
//! external addresses its account creation generated, the restored window, so it must extend
//! the window as scanning finds used addresses for the next transparent UTXO refresh to read
//! the outstanding receiver.
//!
//! The restored window ends one gap limit past the account's default address, whose index
//! depends on the seed, so each case measures the window and lays the history out relative to
//! it. The chain serves every receive and spend in compact form, and the source reports each
//! receiver's real unspent set: none for a spent address, the outstanding output for the
//! last. Each case checks the transparent balance, that the history lists every receive and
//! spend exactly once, and that a shielding spends the outstanding output. The cases differ in
//! the gap limit, how far the used run reaches, and whether one scan batch or one batch per
//! window delivers the history.

use std::sync::Arc;

use zally_chain::{ChainSource, TransparentUtxo};
use zally_core::{
    BlockHeight, CompactTransaction, CompactTransparentInput, CompactTransparentOutput,
    IdempotencyKey, Network, TransparentGapLimit, TxId, Zatoshis,
};
use zally_keys::{Mnemonic, SeedMaterial, SeedSealing as _};
use zally_storage::{Sqlite, SqliteOptions, WalletStorage as _};
use zally_testkit::{InMemorySealing, MockChainSource, MockChainSourceHandle, TempWalletPath};
use zally_wallet::{TransactionHistoryRequest, Wallet};
use zcash_keys::keys::transparent::{IncomingViewingKey as _, NonHardenedChildIndex};
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;
use zcash_transparent::address::{Script, TransparentAddress};

use super::reorg_fixtures::{
    ChainWallet, FixtureError, regtest_with_nu7_from_height_one, sapling_trees_after,
    shield_into_sapling, transaction_id_submitter,
};

/// The BIP 39 test-vector phrase, so every run restores the same seed.
const RESTORED_PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon \
    abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon \
    abandon abandon abandon abandon art";
/// The external gap limit of [`TransparentGapLimit::DEFAULT`], the BIP 44 standard.
const STANDARD_GAP: u32 = 20;
/// External addresses searched for the end of the restored window.
const WINDOW_PROBE_COUNT: u32 = 256;
const RESTORE_TIP_HEIGHT: u32 = 1;
const FIRST_ACTIVITY_HEIGHT: u32 = 2;
/// Blocks between the outstanding output and the tip: the 100 confirmations a shielding
/// requires of an untrusted transparent output.
const CONFIRMATION_MARGIN: u32 = 100;
/// Blocks the chain grows after recovery before the shielding: a shielding anchors to a
/// scanned checkpoint at least the trusted depth of 3 blocks below its target height.
const ANCHOR_DEPTH_BLOCKS: u32 = 3;
const RECEIVED_ZAT: u64 = 100_000;
const SPEND_FEE_ZAT: u64 = 10_000;
const OUTSTANDING_ZAT: u64 = 250_000;
const FOREIGN_KEY_HASH: [u8; 20] = [0x5e; 20];
const RECEIVE_TAG: u8 = 0xa1;
const SPEND_TAG: u8 = 0xb2;
/// Bounds the refresh rounds; each round can only add receivers the previous one exposed.
const MAX_REFRESH_ROUNDS: usize = 8;

#[derive(Clone, Copy, Debug)]
enum UsedRun {
    /// The used addresses and the outstanding one all lie inside the restored window.
    InsideRestoredWindow,
    /// The used addresses fill the restored window and one more gap-limit window, so at
    /// least two full windows.
    PastRestoredWindow,
}

#[derive(Clone, Copy, Debug)]
enum ScanSchedule {
    /// The whole history reaches the wallet in one compact scan batch.
    OneBatch,
    /// The restored window's history, then each later gap-limit window's, reaches the wallet
    /// in its own scan batch.
    BatchPerWindow,
}

#[derive(Clone, Copy, Debug)]
struct RecoveryLayout {
    gap: u32,
    run: UsedRun,
    schedule: ScanSchedule,
}

/// The history a layout produces for one restored window.
#[derive(Clone, Copy, Debug)]
struct HistoryPlan {
    layout: RecoveryLayout,
    restored_window: u32,
    used_address_count: u32,
}

impl HistoryPlan {
    fn new(layout: RecoveryLayout, restored_window: u32) -> Self {
        let used_address_count = match layout.run {
            UsedRun::InsideRestoredWindow => restored_window.saturating_sub(1),
            UsedRun::PastRestoredWindow => restored_window + layout.gap,
        };
        Self {
            layout,
            restored_window,
            used_address_count,
        }
    }

    const fn receive_height(index: u32) -> u32 {
        FIRST_ACTIVITY_HEIGHT + 2 * index
    }

    const fn outstanding_height(self) -> u32 {
        Self::receive_height(self.used_address_count)
    }

    const fn tip_height(self) -> u32 {
        self.outstanding_height() + CONFIRMATION_MARGIN
    }

    /// `(tx_id, mined_height, delta_zat)` of every transaction the run takes part in, sorted by
    /// transaction ID.
    fn expected_history(self) -> Vec<(TxId, u32, i64)> {
        let received = i64::try_from(RECEIVED_ZAT).unwrap_or(i64::MAX);
        let mut expected: Vec<(TxId, u32, i64)> = (0..self.used_address_count)
            .flat_map(|index| {
                let receive_height = Self::receive_height(index);
                [
                    (tagged_tx_id(RECEIVE_TAG, index), receive_height, received),
                    (
                        tagged_tx_id(SPEND_TAG, index),
                        receive_height + 1,
                        -received,
                    ),
                ]
            })
            .chain(std::iter::once((
                tagged_tx_id(RECEIVE_TAG, self.used_address_count),
                self.outstanding_height(),
                i64::try_from(OUTSTANDING_ZAT).unwrap_or(i64::MAX),
            )))
            .collect();
        expected.sort_unstable_by_key(|(tx_id, _, _)| *tx_id.as_bytes());
        expected
    }

    /// Tip after each scan batch the schedule delivers.
    fn batch_tips(self) -> Vec<u32> {
        match self.layout.schedule {
            ScanSchedule::OneBatch => vec![self.tip_height()],
            ScanSchedule::BatchPerWindow => (self.restored_window..=self.used_address_count)
                .step_by(usize::try_from(self.layout.gap).unwrap_or(usize::MAX))
                .map(|window_end| Self::receive_height(window_end - 1) + 1)
                .chain(std::iter::once(self.tip_height()))
                .collect(),
        }
    }
}

/// One scan step a `Wallet::sync` or `Wallet::scan_queued_range` call committed.
#[derive(Clone, Copy, Debug)]
struct ScannedBatch {
    from_height: u32,
    to_height: u32,
}

/// What the restored wallet knew and found.
struct Recovery {
    base: ChainWallet,
    plan: HistoryPlan,
    batches: Vec<ScannedBatch>,
    /// Highest external index among `0..=used` the wallet listed as a receiver after its
    /// scan, before any refresh.
    highest_known_index_after_scan: Option<usize>,
    refresh_receiver_counts: Vec<u64>,
    outstanding_tx_id: TxId,
}

async fn recover(layout: RecoveryLayout) -> Result<Recovery, FixtureError> {
    let network = regtest_with_nu7_from_height_one();
    let mnemonic = Mnemonic::from_phrase(RESTORED_PHRASE)
        .map_err(|_| FixtureError::Fixture("restored phrase"))?;
    let seed = SeedMaterial::from_mnemonic(&mnemonic, "");
    let chain = Arc::new(MockChainSource::new(network));
    let chain_handle = chain.handle();
    chain_handle.advance_tip(BlockHeight::from(RESTORE_TIP_HEIGHT));
    let gap_limit = TransparentGapLimit {
        external: layout.gap,
        ..TransparentGapLimit::DEFAULT
    };
    let base = restore(network, seed, gap_limit, chain, chain_handle).await?;

    let probe = external_scripts(network, &base.seed, WINDOW_PROBE_COUNT)?;
    let restored_window = known_prefix(&base, &probe).await?;
    if restored_window < layout.gap || restored_window >= WINDOW_PROBE_COUNT {
        return Err(FixtureError::Fixture(
            "the restored window must span at least one gap limit inside the probe",
        ));
    }
    let plan = HistoryPlan::new(layout, restored_window);
    let scripts = external_scripts(network, &base.seed, plan.used_address_count + 1)?;
    let outstanding_tx_id = mine_history(&base.chain_handle, plan, &scripts)?;

    let mut batches = Vec::new();
    for tip in plan.batch_tips() {
        base.chain_handle.advance_tip(BlockHeight::from(tip));
        batches.extend(sync_recording_batches(&base.wallet, base.chain.as_ref()).await?);
    }

    let receivers = base.storage.list_transparent_receivers().await?;
    let highest_known_index_after_scan = scripts.iter().rposition(|script| {
        receivers
            .iter()
            .any(|receiver| &receiver.script_pub_key_bytes == script)
    });

    let mut refresh_receiver_counts: Vec<u64> = Vec::new();
    for _ in 0..MAX_REFRESH_ROUNDS {
        let visited = base
            .wallet
            .refresh_transparent_utxos(base.chain.as_ref())
            .await?
            .receivers_visited;
        let is_settled = refresh_receiver_counts.last() == Some(&visited);
        refresh_receiver_counts.push(visited);
        if is_settled {
            break;
        }
    }

    Ok(Recovery {
        base,
        plan,
        batches,
        highest_known_index_after_scan,
        refresh_receiver_counts,
        outstanding_tx_id,
    })
}

/// Restores a wallet from `seed` at birthday 1, the way an operator recovers a lost store.
async fn restore(
    network: Network,
    seed: SeedMaterial,
    gap_limit: TransparentGapLimit,
    chain: Arc<MockChainSource>,
    chain_handle: MockChainSourceHandle,
) -> Result<ChainWallet, FixtureError> {
    let temp = TempWalletPath::create()?;
    let (spend_bytes, output_bytes) = wagyu_zcash_parameters::load_sapling_parameters();
    let spend_path = temp.dir().join(zcash_proofs::SAPLING_SPEND_NAME);
    let output_path = temp.dir().join(zcash_proofs::SAPLING_OUTPUT_NAME);
    std::fs::write(&spend_path, spend_bytes)?;
    std::fs::write(&output_path, output_bytes)?;
    let mut storage_options = SqliteOptions::for_network(network, temp.db_path())
        .with_sapling_proving_parameters(spend_path, output_path);
    storage_options.gap_limit = gap_limit;
    let storage = Sqlite::new(storage_options);
    let sealing = InMemorySealing::new();
    sealing
        .seal_seed(&seed)
        .await
        .map_err(|_| FixtureError::Fixture("sealing the restored seed"))?;
    let (wallet, account_id) = Wallet::builder(network, sealing, storage.clone())
        .open_or_create_account(chain.as_ref(), BlockHeight::from(1))
        .await?;
    Ok(ChainWallet {
        temp,
        wallet,
        storage,
        account_id,
        chain,
        chain_handle,
        network,
        seed,
    })
}

/// Number of leading `scripts` the wallet lists as receivers.
async fn known_prefix(base: &ChainWallet, scripts: &[Vec<u8>]) -> Result<u32, FixtureError> {
    let receivers = base.storage.list_transparent_receivers().await?;
    let known = scripts
        .iter()
        .take_while(|script| {
            receivers
                .iter()
                .any(|receiver| &receiver.script_pub_key_bytes == *script)
        })
        .count();
    u32::try_from(known).map_err(|_| FixtureError::Fixture("restored window size"))
}

/// `scriptPubKey` bytes of the seed's external transparent addresses `0..count`.
fn external_scripts(
    network: Network,
    seed: &SeedMaterial,
    count: u32,
) -> Result<Vec<Vec<u8>>, FixtureError> {
    let ufvk = zally_keys::derive_ufvk(network, seed, zip32::AccountId::ZERO)
        .map_err(|_| FixtureError::Fixture("viewing key"))?;
    let external = ufvk
        .p2pkh()
        .ok_or(FixtureError::Fixture("the viewing key has no P2PKH part"))?
        .derive_external_ivk()
        .map_err(|_| FixtureError::Fixture("external transparent key"))?;
    (0..count)
        .map(|index| {
            let child = NonHardenedChildIndex::from_index(index)
                .ok_or(FixtureError::Fixture("address index"))?;
            let address = external
                .derive_address(child)
                .map_err(|_| FixtureError::Fixture("external transparent address"))?;
            Ok(script_bytes(&address))
        })
        .collect()
}

fn script_bytes(address: &TransparentAddress) -> Vec<u8> {
    Script::from(address.script()).0.0
}

/// Mines a receive and its spend for each used address, then the outstanding receive, and
/// serves the outstanding receiver's unspent set. Returns the outstanding transaction's id.
fn mine_history(
    chain_handle: &MockChainSourceHandle,
    plan: HistoryPlan,
    scripts: &[Vec<u8>],
) -> Result<TxId, FixtureError> {
    let foreign_script = script_bytes(&TransparentAddress::PublicKeyHash(FOREIGN_KEY_HASH));
    let empty_trees = sapling_trees_after(&[])?;
    for (index, script) in (0..plan.used_address_count).zip(scripts) {
        let receive_height = HistoryPlan::receive_height(index);
        let received = tagged_tx_id(RECEIVE_TAG, index);
        chain_handle.mine_transactions(
            BlockHeight::from(receive_height),
            vec![transparent_transaction(
                received,
                Vec::new(),
                script.clone(),
                RECEIVED_ZAT,
            )?],
            empty_trees.clone(),
        );
        chain_handle.mine_transactions(
            BlockHeight::from(receive_height + 1),
            vec![transparent_transaction(
                tagged_tx_id(SPEND_TAG, index),
                vec![CompactTransparentInput {
                    previous_tx_id: received,
                    previous_output_index: 0,
                }],
                foreign_script.clone(),
                RECEIVED_ZAT - SPEND_FEE_ZAT,
            )?],
            empty_trees.clone(),
        );
    }

    let outstanding_script = scripts
        .get(usize::try_from(plan.used_address_count).unwrap_or(usize::MAX))
        .cloned()
        .ok_or(FixtureError::Fixture("outstanding address"))?;
    let outstanding_tx_id = tagged_tx_id(RECEIVE_TAG, plan.used_address_count);
    let outstanding_height = BlockHeight::from(plan.outstanding_height());
    chain_handle.mine_transactions(
        outstanding_height,
        vec![transparent_transaction(
            outstanding_tx_id,
            Vec::new(),
            outstanding_script.clone(),
            OUTSTANDING_ZAT,
        )?],
        empty_trees,
    );
    chain_handle.serve_transparent_utxos(
        outstanding_script.clone(),
        vec![TransparentUtxo {
            tx_id: outstanding_tx_id,
            output_index: 0,
            value_zat: zatoshis(OUTSTANDING_ZAT)?,
            confirmed_at_height: outstanding_height,
            script_pub_key_bytes: outstanding_script,
        }],
    );
    Ok(outstanding_tx_id)
}

/// A non-coinbase transaction spending `inputs` into one output of `amount_zat` to `script`.
fn transparent_transaction(
    tx_id: TxId,
    inputs: Vec<CompactTransparentInput>,
    script: Vec<u8>,
    amount_zat: u64,
) -> Result<CompactTransaction, FixtureError> {
    Ok(CompactTransaction {
        index: 1,
        tx_id,
        fee_zat: None,
        sapling_spends: Vec::new(),
        sapling_outputs: Vec::new(),
        orchard_actions: Vec::new(),
        ironwood_actions: Vec::new(),
        transparent_inputs: inputs,
        transparent_outputs: vec![CompactTransparentOutput {
            value_zat: zatoshis(amount_zat)?,
            script_pub_key_bytes: script,
        }],
    })
}

fn tagged_tx_id(tag: u8, index: u32) -> TxId {
    let mut bytes = [tag; 32];
    bytes[..4].copy_from_slice(&index.to_le_bytes());
    TxId::from_bytes(bytes)
}

fn zatoshis(zat: u64) -> Result<Zatoshis, FixtureError> {
    Zatoshis::try_from(zat).map_err(|_| FixtureError::Fixture("zatoshi value out of range"))
}

/// Drives `Wallet::sync` and `Wallet::scan_queued_range` to the tip, recording every scan
/// step that committed blocks.
async fn sync_recording_batches(
    wallet: &Wallet,
    chain: &dyn ChainSource,
) -> Result<Vec<ScannedBatch>, FixtureError> {
    let mut batches = Vec::new();
    for _ in 0..64 {
        let synced = wallet.sync(chain).await?;
        if synced.block_count == 0 {
            return Ok(batches);
        }
        batches.push(ScannedBatch {
            from_height: synced.scanned_from_height.as_u32(),
            to_height: synced.scanned_to_height.as_u32(),
        });
        loop {
            let queued = wallet.scan_queued_range(chain).await?;
            if queued.block_count == 0 {
                break;
            }
            batches.push(ScannedBatch {
                from_height: queued.scanned_from_height.as_u32(),
                to_height: queued.scanned_to_height.as_u32(),
            });
        }
    }
    Err(FixtureError::Fixture("the wallet never reached the tip"))
}

/// Recovers `layout` and checks the outstanding output's balance, history, and selection.
async fn assert_recovers_outstanding_output(layout: RecoveryLayout) -> Result<(), FixtureError> {
    let recovery = recover(layout).await?;
    let base = &recovery.base;
    let plan = recovery.plan;
    let evidence = format!(
        "plan {plan:?}, scan batches {:?}, highest external index known after the scan {:?}, \
         receivers visited per refresh {:?}",
        recovery.batches, recovery.highest_known_index_after_scan, recovery.refresh_receiver_counts,
    );

    if matches!(layout.schedule, ScanSchedule::OneBatch) {
        let activity = FIRST_ACTIVITY_HEIGHT..=plan.outstanding_height();
        assert!(
            recovery.batches.iter().any(|batch| {
                batch.from_height <= *activity.start() && *activity.end() <= batch.to_height
            }),
            "every receive and spend must reach the wallet in one scan batch: {evidence}"
        );
    }

    let balance = base.wallet.get_account_balance(base.account_id).await?;
    assert_eq!(
        balance.transparent_mature_zat.as_u64(),
        OUTSTANDING_ZAT,
        "the restored wallet holds exactly the outstanding output: {balance:?}; {evidence}"
    );

    let history = base
        .wallet
        .list_transaction_history(
            base.account_id,
            TransactionHistoryRequest::first_page(TransactionHistoryRequest::MAX_ENTRY_COUNT),
        )
        .await?;
    let mut listed_history: Vec<(TxId, u32, i64)> = history
        .entries
        .iter()
        .map(|entry| (entry.tx_id, entry.mined_height.as_u32(), entry.delta_zat))
        .collect();
    listed_history.sort_unstable_by_key(|(tx_id, _, _)| *tx_id.as_bytes());
    assert_eq!(
        listed_history,
        plan.expected_history(),
        "history lists every receive and spend of the run and the outstanding receive, each \
         once; {evidence}"
    );

    base.chain_handle
        .advance_tip(BlockHeight::from(plan.tip_height() + ANCHOR_DEPTH_BLOCKS));
    sync_recording_batches(&base.wallet, base.chain.as_ref()).await?;
    let submitter = transaction_id_submitter(base.network);
    let key = IdempotencyKey::try_from("shield-recovered")
        .map_err(|_| FixtureError::Fixture("idempotency key"))?;
    shield_into_sapling(base, key, &submitter).await?;
    let submissions = submitter.handle().submitted_bytes();
    let [raw] = submissions.as_slice() else {
        return Err(FixtureError::Fixture("expected exactly one shielding"));
    };
    let shielding = Transaction::read(raw.as_slice(), BranchId::Nu7)?;
    let spent: Vec<[u8; 32]> = shielding.transparent_bundle().map_or_default(|bundle| {
        bundle
            .vin()
            .iter()
            .map(|input| *input.prevout().hash())
            .collect()
    });
    assert_eq!(
        spent,
        vec![*recovery.outstanding_tx_id.as_bytes()],
        "the shielding selects the outstanding output and nothing else; {evidence}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standard_gap_finds_an_output_inside_the_restored_window() -> Result<(), FixtureError> {
    assert_recovers_outstanding_output(RecoveryLayout {
        gap: STANDARD_GAP,
        run: UsedRun::InsideRestoredWindow,
        schedule: ScanSchedule::OneBatch,
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standard_gap_finds_an_output_after_spent_windows_scanned_apart() -> Result<(), FixtureError>
{
    assert_recovers_outstanding_output(RecoveryLayout {
        gap: STANDARD_GAP,
        run: UsedRun::PastRestoredWindow,
        schedule: ScanSchedule::BatchPerWindow,
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standard_gap_finds_an_output_after_spent_windows_scanned_together()
-> Result<(), FixtureError> {
    assert_recovers_outstanding_output(RecoveryLayout {
        gap: STANDARD_GAP,
        run: UsedRun::PastRestoredWindow,
        schedule: ScanSchedule::OneBatch,
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn small_gap_finds_an_output_after_spent_windows_scanned_together() -> Result<(), FixtureError>
{
    assert_recovers_outstanding_output(RecoveryLayout {
        gap: 3,
        run: UsedRun::PastRestoredWindow,
        schedule: ScanSchedule::OneBatch,
    })
    .await
}
