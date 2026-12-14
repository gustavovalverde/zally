//! One `WalletStorage::scan_blocks` call records every transparent output of its batch that
//! pays the wallet, including outputs at receivers the wallet learns of only because earlier
//! outputs of the same batch used the addresses before them.
//!
//! Each case shields a recorded transparent UTXO into Sapling, then serves one batch holding a
//! run of consecutive external addresses that each receive and then spend, reaching past the
//! window the wallet knew when the batch began, and one output left unspent at the address after
//! the run. The shielding is mined either first in that batch or in the batch before it. Each
//! case checks the balance, the history, the receivers, and that the Sapling note stays
//! spendable, and that scanning the same batch again changes none of them.

use std::collections::HashMap;

use tempfile::TempDir;
use zally_core::{
    AccountId, BlockHash, BlockHeight, CompactBlockArtifact, CompactChainMetadata,
    CompactSaplingOutput, CompactTransaction, CompactTransparentInput, CompactTransparentOutput,
    Network, TransparentGapLimit, TreeStateArtifact, TxId, Zatoshis,
};
use zally_keys::{SeedMaterial, SeedMaterialError};
use zally_storage::{
    AccountBalanceRow, ProposalPaymentRequest, ScanRequest, ShieldTransparentRequest, Sqlite,
    SqliteOptions, StorageError, TransactionHistoryEntry, TransparentUtxoRow, WalletStorage,
};
use zcash_keys::address::Address;
use zcash_primitives::transaction::Transaction;
use zcash_protocol::ShieldedPool;
use zcash_protocol::consensus::BranchId;
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_transparent::address::{Script, TransparentAddress};
use zcash_transparent::keys::{IncomingViewingKey as _, NonHardenedChildIndex};

#[path = "fixtures/sapling_proving_parameters.rs"]
mod sapling_proving_parameters;

const GAP: u32 = 3;
const FUNDED_TIP_HEIGHT: u32 = 110;
const SHIELDING_HEIGHT: u32 = FUNDED_TIP_HEIGHT + 1;
const FIRST_RUN_HEIGHT: u32 = SHIELDING_HEIGHT + 1;
/// Blocks past the last output, enough for the shielded receive to clear the trusted
/// confirmation depth a proposal requires.
const TIP_MARGIN_BLOCKS: u32 = 10;
/// External addresses searched for the end of the window known before the batch.
const WINDOW_PROBE_COUNT: u32 = 128;
const FUNDING_TX_ID: [u8; 32] = [0x77; 32];
const FUNDING_ZAT: u64 = 1_000_000;
const RECEIVED_ZAT: u64 = 100_000;
const SPEND_FEE_ZAT: u64 = 10_000;
const OUTSTANDING_ZAT: u64 = 250_000;
const PROPOSED_ZAT: u64 = 50_000;
const FOREIGN_KEY_HASH: [u8; 20] = [0x5e; 20];
const RECEIVE_TAG: u8 = 0xa1;
const SPEND_TAG: u8 = 0xb2;
const EMPTY_FRONTIER: [u8; 3] = [0, 0, 0];

#[derive(Clone, Copy, Debug)]
enum ShieldingPlacement {
    /// The shielding is the first block of the batch that crosses the window.
    FirstInBatch,
    /// The shielding is scanned in its own batch before the one that crosses the window.
    BatchBefore,
}

/// What the wallet holds after a scan, compared before and after scanning the batch again.
#[derive(Debug, PartialEq, Eq)]
struct WalletView {
    balance: AccountBalanceRow,
    history: Vec<TransactionHistoryEntry>,
    receiver_scripts: Vec<Vec<u8>>,
}

struct FundedWallet {
    storage: Sqlite,
    account_id: AccountId,
    network: Network,
    shielding: Transaction,
    _temp: TempDir,
}

fn regtest_from_height_one() -> Network {
    let height_one = Some(zcash_protocol::consensus::BlockHeight::from_u32(1));
    Network::Regtest(LocalNetwork {
        overwinter: height_one,
        sapling: height_one,
        blossom: height_one,
        heartwood: height_one,
        canopy: height_one,
        nu5: height_one,
        nu6: height_one,
        nu6_1: height_one,
        nu6_2: height_one,
        nu6_3: height_one,
        nu7: height_one,
    })
}

fn synthetic_hash(height: u32) -> BlockHash {
    if height == 0 {
        return BlockHash::from_bytes([0; 32]);
    }
    let mut bytes = [0x7a; 32];
    bytes[..4].copy_from_slice(&height.to_le_bytes());
    BlockHash::from_bytes(bytes)
}

fn block(
    height: u32,
    transactions: Vec<CompactTransaction>,
    sapling_size: u32,
) -> CompactBlockArtifact {
    CompactBlockArtifact {
        height: BlockHeight::from(height),
        block_hash: synthetic_hash(height),
        previous_block_hash: synthetic_hash(height - 1),
        block_time_seconds: height,
        transactions,
        chain_metadata: CompactChainMetadata {
            sapling_commitment_tree_size: sapling_size,
            orchard_commitment_tree_size: 0,
            ironwood_commitment_tree_size: 0,
        },
    }
}

fn tree_state(network: Network, height: u32, sapling_frontier: &[u8]) -> TreeStateArtifact {
    let empty = if height == 0 {
        Vec::new()
    } else {
        EMPTY_FRONTIER.to_vec()
    };
    TreeStateArtifact {
        network,
        height: BlockHeight::from(height),
        block_hash: synthetic_hash(height),
        block_time_seconds: height,
        sapling_final_state_bytes: if sapling_frontier.is_empty() {
            empty.clone()
        } else {
            sapling_frontier.to_vec()
        },
        orchard_final_state_bytes: empty.clone(),
        ironwood_final_state_bytes: empty,
    }
}

/// A wallet with gap limit [`GAP`] that scanned to [`FUNDED_TIP_HEIGHT`] and shielded a
/// recorded transparent UTXO into Sapling, not yet mined.
async fn funded_wallet() -> Result<FundedWallet, TestError> {
    let network = regtest_from_height_one();
    let temp = TempDir::new()?;
    let proving_parameters =
        sapling_proving_parameters::create_sapling_proving_parameters(temp.path())?;
    let mut options = SqliteOptions::for_network(network, temp.path().join("wallet.db"))
        .with_sapling_proving_parameters(proving_parameters.spend, proving_parameters.output);
    options.gap_limit = TransparentGapLimit {
        external: GAP,
        ..TransparentGapLimit::DEFAULT
    };
    let storage = Sqlite::new(options);
    storage.open_or_create().await?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])?;
    let account_id = storage
        .create_account_for_seed(&seed, tree_state(network, 0, &[]))
        .await?;
    storage
        .update_chain_tip(BlockHeight::from(FUNDED_TIP_HEIGHT))
        .await?;
    for chunk_start in (1..=FUNDED_TIP_HEIGHT).step_by(10) {
        let chunk_end = (chunk_start + 9).min(FUNDED_TIP_HEIGHT);
        storage
            .scan_blocks(ScanRequest::new(
                (chunk_start..=chunk_end)
                    .map(|height| block(height, Vec::new(), 0))
                    .collect(),
                BlockHeight::from(chunk_start),
                tree_state(network, chunk_start - 1, &[]),
            ))
            .await?;
    }

    let address = storage
        .derive_next_address_with_transparent(account_id)
        .await?;
    let transparent = address.transparent().copied().ok_or(TestError::Fixture(
        "derived address has no transparent receiver",
    ))?;
    storage
        .record_transparent_utxos(
            None,
            vec![TransparentUtxoRow::new(
                TxId::from_bytes(FUNDING_TX_ID),
                0,
                zatoshis(FUNDING_ZAT)?,
                BlockHeight::from(1),
                script_bytes(&transparent),
            )],
        )
        .await?;
    let prepared = storage
        .shield_transparent_funds(
            ShieldTransparentRequest::new(account_id, zatoshis(1_000)?)
                .with_destination_pool(ShieldedPool::Sapling),
            &seed,
        )
        .await?
        .pop()
        .ok_or(TestError::Fixture("shielding returned no transaction"))?;
    let shielding = Transaction::read(prepared.raw_bytes.as_slice(), BranchId::Nu7)?;
    Ok(FundedWallet {
        storage,
        account_id,
        network,
        shielding,
        _temp: temp,
    })
}

/// `scriptPubKey` bytes of the account's external transparent addresses `0..count`.
async fn external_scripts(wallet: &FundedWallet, count: u32) -> Result<Vec<Vec<u8>>, TestError> {
    let ufvk = wallet.storage.get_account_ufvk(wallet.account_id).await?;
    let external = ufvk
        .as_unified_full_viewing_key()
        .p2pkh()
        .ok_or(TestError::Fixture("the viewing key has no P2PKH part"))?
        .derive_external_ivk()
        .map_err(|_| TestError::Fixture("external transparent key"))?;
    (0..count)
        .map(|index| {
            let child = NonHardenedChildIndex::from_index(index)
                .ok_or(TestError::Fixture("address index"))?;
            let address = external
                .derive_address(child)
                .map_err(|_| TestError::Fixture("external transparent address"))?;
            Ok(script_bytes(&address))
        })
        .collect()
}

fn script_bytes(address: &TransparentAddress) -> Vec<u8> {
    Script::from(address.script()).0.0
}

/// Number of leading `scripts` the wallet lists as receivers.
async fn known_prefix(wallet: &FundedWallet, scripts: &[Vec<u8>]) -> Result<u32, TestError> {
    let receivers = wallet.storage.list_transparent_receivers().await?;
    let known = scripts
        .iter()
        .take_while(|script| {
            receivers
                .iter()
                .any(|receiver| &receiver.script_pub_key_bytes == *script)
        })
        .count();
    u32::try_from(known).map_err(|_| TestError::Fixture("known window size"))
}

fn tagged_tx_id(tag: u8, index: u32) -> TxId {
    let mut bytes = [tag; 32];
    bytes[..4].copy_from_slice(&index.to_le_bytes());
    TxId::from_bytes(bytes)
}

const fn receive_height(index: u32) -> u32 {
    FIRST_RUN_HEIGHT + 2 * index
}

fn transparent_transaction(
    tx_id: TxId,
    inputs: Vec<CompactTransparentInput>,
    script: Vec<u8>,
    value_zat: u64,
) -> Result<CompactTransaction, TestError> {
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
            value_zat: zatoshis(value_zat)?,
            script_pub_key_bytes: script,
        }],
    })
}

/// Transactions mined at each height of the run: a receive and its spend per used address,
/// then the outstanding receive at address `used_count`.
fn run_transactions(
    scripts: &[Vec<u8>],
    used_count: u32,
) -> Result<HashMap<u32, CompactTransaction>, TestError> {
    let foreign_script = script_bytes(&TransparentAddress::PublicKeyHash(FOREIGN_KEY_HASH));
    let mut mined = HashMap::new();
    for (index, script) in (0..used_count).zip(scripts) {
        let received = tagged_tx_id(RECEIVE_TAG, index);
        mined.insert(
            receive_height(index),
            transparent_transaction(received, Vec::new(), script.clone(), RECEIVED_ZAT)?,
        );
        mined.insert(
            receive_height(index) + 1,
            transparent_transaction(
                tagged_tx_id(SPEND_TAG, index),
                vec![CompactTransparentInput {
                    previous_tx_id: received,
                    previous_output_index: 0,
                }],
                foreign_script.clone(),
                RECEIVED_ZAT - SPEND_FEE_ZAT,
            )?,
        );
    }
    let outstanding_script = scripts
        .get(usize::try_from(used_count).unwrap_or(usize::MAX))
        .cloned()
        .ok_or(TestError::Fixture("outstanding address"))?;
    mined.insert(
        receive_height(used_count),
        transparent_transaction(
            tagged_tx_id(RECEIVE_TAG, used_count),
            Vec::new(),
            outstanding_script,
            OUTSTANDING_ZAT,
        )?,
    );
    Ok(mined)
}

fn compact_shielding(transaction: &Transaction) -> Result<CompactTransaction, TestError> {
    let bundle = transaction.sapling_bundle().ok_or(TestError::Fixture(
        "shielding to Sapling must carry a Sapling bundle",
    ))?;
    let sapling_outputs = bundle
        .shielded_outputs()
        .iter()
        .map(|output| {
            let ciphertext: [u8; 52] = output.enc_ciphertext()[..52]
                .try_into()
                .map_err(|_| TestError::Fixture("Sapling ciphertext is shorter than 52 bytes"))?;
            Ok(CompactSaplingOutput {
                commitment_bytes: output.cmu().to_bytes(),
                ephemeral_key_bytes: output.ephemeral_key().0,
                ciphertext_bytes: ciphertext,
            })
        })
        .collect::<Result<Vec<_>, TestError>>()?;
    Ok(CompactTransaction {
        index: 1,
        tx_id: TxId::from_bytes(*transaction.txid().as_ref()),
        fee_zat: None,
        sapling_spends: Vec::new(),
        sapling_outputs,
        orchard_actions: Vec::new(),
        ironwood_actions: Vec::new(),
        transparent_inputs: vec![CompactTransparentInput {
            previous_tx_id: TxId::from_bytes(FUNDING_TX_ID),
            previous_output_index: 0,
        }],
        transparent_outputs: Vec::new(),
    })
}

fn sapling_frontier_bytes(transaction: &Transaction) -> Result<Vec<u8>, TestError> {
    let bundle = transaction.sapling_bundle().ok_or(TestError::Fixture(
        "shielding to Sapling must carry a Sapling bundle",
    ))?;
    let mut tree = incrementalmerkletree::frontier::CommitmentTree::<sapling::Node, 32>::empty();
    for output in bundle.shielded_outputs() {
        tree.append(sapling::Node::from_cmu(output.cmu()))
            .map_err(|()| TestError::Fixture("synthetic Sapling tree is full"))?;
    }
    let mut bytes = Vec::new();
    zcash_primitives::merkle_tree::write_commitment_tree(&tree, &mut bytes)?;
    Ok(bytes)
}

/// Value the shielding moved into Sapling.
fn shielded_zat(transaction: &Transaction) -> Result<u64, TestError> {
    let value_balance = transaction
        .sapling_bundle()
        .map(|bundle| i64::from(*bundle.value_balance()))
        .ok_or(TestError::Fixture("shielding has no Sapling bundle"))?;
    u64::try_from(-value_balance).map_err(|_| TestError::Fixture("shielding value balance"))
}

fn zatoshis(zat: u64) -> Result<Zatoshis, TestError> {
    Zatoshis::try_from(zat).map_err(|_| TestError::Fixture("zatoshi value out of range"))
}

async fn wallet_view(wallet: &FundedWallet) -> Result<WalletView, TestError> {
    let history = wallet
        .storage
        .list_transaction_history(wallet.account_id, None, 500)
        .await?;
    if history.has_more_rows {
        return Err(TestError::Fixture("the history spans more than one page"));
    }
    let mut receiver_scripts: Vec<Vec<u8>> = wallet
        .storage
        .list_transparent_receivers()
        .await?
        .into_iter()
        .map(|receiver| receiver.script_pub_key_bytes)
        .collect();
    receiver_scripts.sort();
    Ok(WalletView {
        balance: wallet
            .storage
            .get_account_balance(wallet.account_id)
            .await?,
        history: history.rows,
        receiver_scripts,
    })
}

/// The chain after the funded wallet's tip: the shielding, then the run that crosses the window.
struct CrossingChain {
    network: Network,
    placement: ShieldingPlacement,
    used_count: u32,
    tip_height: u32,
    outstanding_script: Vec<u8>,
    mined: HashMap<u32, CompactTransaction>,
    sapling_size: u32,
    sapling_frontier: Vec<u8>,
}

impl CrossingChain {
    /// Lays the run out from the window `wallet` knows now, so it reaches one gap limit past it.
    async fn new(wallet: &FundedWallet, placement: ShieldingPlacement) -> Result<Self, TestError> {
        let probe = external_scripts(wallet, WINDOW_PROBE_COUNT).await?;
        let known_window = known_prefix(wallet, &probe).await?;
        if known_window < GAP || known_window + GAP >= WINDOW_PROBE_COUNT {
            return Err(TestError::Fixture(
                "the known window must span a gap limit inside the probe",
            ));
        }
        let used_count = known_window + GAP;
        let mut mined = run_transactions(&probe, used_count)?;
        mined.insert(SHIELDING_HEIGHT, compact_shielding(&wallet.shielding)?);
        let sapling_size = u32::try_from(
            wallet
                .shielding
                .sapling_bundle()
                .map_or(0, |bundle| bundle.shielded_outputs().len()),
        )
        .map_err(|_| TestError::Fixture("Sapling output count"))?;
        Ok(Self {
            network: wallet.network,
            placement,
            used_count,
            tip_height: receive_height(used_count) + TIP_MARGIN_BLOCKS,
            outstanding_script: probe
                .get(usize::try_from(used_count).unwrap_or(usize::MAX))
                .cloned()
                .ok_or(TestError::Fixture("outstanding address"))?,
            mined,
            sapling_size,
            sapling_frontier: sapling_frontier_bytes(&wallet.shielding)?,
        })
    }

    fn blocks_through(&self, from_height: u32, to_height: u32) -> Vec<CompactBlockArtifact> {
        (from_height..=to_height)
            .map(|height| {
                block(
                    height,
                    self.mined.get(&height).cloned().into_iter().collect(),
                    self.sapling_size,
                )
            })
            .collect()
    }

    /// Records the tip and, when the shielding precedes the crossing batch, scans it alone.
    async fn prepare(&self, wallet: &FundedWallet) -> Result<(), TestError> {
        let tip = BlockHeight::from(self.tip_height);
        wallet.storage.update_chain_tip(tip).await?;
        wallet.storage.record_chain_tips(tip, tip).await?;
        if matches!(self.placement, ShieldingPlacement::BatchBefore) {
            wallet
                .storage
                .scan_blocks(ScanRequest::new(
                    self.blocks_through(SHIELDING_HEIGHT, SHIELDING_HEIGHT),
                    BlockHeight::from(SHIELDING_HEIGHT),
                    tree_state(self.network, FUNDED_TIP_HEIGHT, &[]),
                ))
                .await?;
        }
        Ok(())
    }

    /// The batch whose run crosses the known window, through the tip.
    fn crossing_request(&self) -> ScanRequest {
        match self.placement {
            ShieldingPlacement::FirstInBatch => ScanRequest::new(
                self.blocks_through(SHIELDING_HEIGHT, self.tip_height),
                BlockHeight::from(SHIELDING_HEIGHT),
                tree_state(self.network, FUNDED_TIP_HEIGHT, &[]),
            ),
            ShieldingPlacement::BatchBefore => ScanRequest::new(
                self.blocks_through(FIRST_RUN_HEIGHT, self.tip_height),
                BlockHeight::from(FIRST_RUN_HEIGHT),
                tree_state(self.network, SHIELDING_HEIGHT, &self.sapling_frontier),
            ),
        }
    }

    /// `(tx_id, mined_height, delta_zat)` of every transaction the wallet took part in, sorted
    /// by transaction ID.
    fn expected_history(
        &self,
        shielding: &Transaction,
    ) -> Result<Vec<(TxId, u32, i64)>, TestError> {
        let funding = i64::try_from(FUNDING_ZAT).unwrap_or(i64::MAX);
        let shielded = i64::try_from(shielded_zat(shielding)?).unwrap_or(i64::MAX);
        let received = i64::try_from(RECEIVED_ZAT).unwrap_or(i64::MAX);
        let mut expected: Vec<(TxId, u32, i64)> = vec![
            (TxId::from_bytes(FUNDING_TX_ID), 1, funding),
            (
                TxId::from_bytes(*shielding.txid().as_ref()),
                SHIELDING_HEIGHT,
                shielded - funding,
            ),
            (
                tagged_tx_id(RECEIVE_TAG, self.used_count),
                receive_height(self.used_count),
                i64::try_from(OUTSTANDING_ZAT).unwrap_or(i64::MAX),
            ),
        ];
        for index in 0..self.used_count {
            expected.push((
                tagged_tx_id(RECEIVE_TAG, index),
                receive_height(index),
                received,
            ));
            expected.push((
                tagged_tx_id(SPEND_TAG, index),
                receive_height(index) + 1,
                -received,
            ));
        }
        expected.sort_unstable_by_key(|(tx_id, _, _)| *tx_id.as_bytes());
        Ok(expected)
    }
}

fn sorted_history(view: &WalletView) -> Vec<(TxId, u32, i64)> {
    let mut listed: Vec<(TxId, u32, i64)> = view
        .history
        .iter()
        .map(|entry| (entry.tx_id, entry.mined_height.as_u32(), entry.delta_zat))
        .collect();
    listed.sort_unstable_by_key(|(tx_id, _, _)| *tx_id.as_bytes());
    listed
}

/// Proposes a payment funded only by Sapling, which needs the shielded note and its witness.
async fn propose_from_sapling(wallet: &FundedWallet) -> Result<(), TestError> {
    let foreign_recipient =
        Address::Transparent(TransparentAddress::PublicKeyHash(FOREIGN_KEY_HASH))
            .encode(&wallet.network.to_parameters());
    wallet
        .storage
        .propose_payment(
            ProposalPaymentRequest::new(
                wallet.account_id,
                foreign_recipient,
                zatoshis(PROPOSED_ZAT)?,
                None,
            )
            .with_source_pool(ShieldedPool::Sapling),
        )
        .await?;
    Ok(())
}

async fn assert_one_scan_crosses_windows(placement: ShieldingPlacement) -> Result<(), TestError> {
    let wallet = funded_wallet().await?;
    let chain = CrossingChain::new(&wallet, placement).await?;
    chain.prepare(&wallet).await?;
    let crossing_block_count =
        u64::try_from(chain.crossing_request().blocks.len()).unwrap_or(u64::MAX);
    let scanned = wallet.storage.scan_blocks(chain.crossing_request()).await?;
    assert_eq!(
        (scanned.scanned_to_height, scanned.block_count),
        (BlockHeight::from(chain.tip_height), crossing_block_count),
        "the scan reports the batch it was given"
    );

    let view = wallet_view(&wallet).await?;
    assert_eq!(
        (
            view.balance.sapling_zat.as_u64(),
            view.balance.transparent_mature_zat.as_u64(),
            view.balance.transparent_immature_zat.as_u64(),
        ),
        (shielded_zat(&wallet.shielding)?, OUTSTANDING_ZAT, 0),
        "the Sapling note and the outstanding output are each credited once: {view:?}"
    );
    assert!(
        view.receiver_scripts.contains(&chain.outstanding_script),
        "the outstanding address is a receiver"
    );
    assert_eq!(
        sorted_history(&view),
        chain.expected_history(&wallet.shielding)?,
        "the history lists the funding, the shielding, and every receive and spend of the run \
         exactly once"
    );

    let rescanned = wallet.storage.scan_blocks(chain.crossing_request()).await?;
    assert_eq!(rescanned, scanned, "a second scan reports the same batch");
    assert_eq!(
        wallet_view(&wallet).await?,
        view,
        "scanning the same batch again changes nothing"
    );
    propose_from_sapling(&wallet).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_scan_crosses_windows_in_the_batch_that_receives_a_shielded_note()
-> Result<(), TestError> {
    assert_one_scan_crosses_windows(ShieldingPlacement::FirstInBatch).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_scan_crosses_windows_after_a_shielded_note() -> Result<(), TestError> {
    assert_one_scan_crosses_windows(ShieldingPlacement::BatchBefore).await
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("seed error: {0}")]
    Seed(#[from] SeedMaterialError),
    #[error("fixture error: {0}")]
    Fixture(&'static str),
}
