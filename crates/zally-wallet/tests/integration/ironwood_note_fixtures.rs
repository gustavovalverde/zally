//! A wallet on a synthetic Regtest chain that owns one spendable Ironwood note.
//!
//! Every upgrade through NU6.3 activates at height 1, and NU7 at a height the test chooses.
//! The wallet shields a recorded transparent UTXO into an Ironwood note, observes that
//! transaction in a compact block, and scans to [`PCZT_CHAIN_TIP_HEIGHT`], so a PCZT created
//! there can spend the note.

use orchard::tree::MerkleHashOrchard;
use tempfile::TempDir;
use zally_core::{
    BlockHash, BlockHeight, CompactBlockArtifact, CompactChainMetadata, CompactShieldedAction,
    CompactTransaction, CompactTransparentInput, Network, TreeStateArtifact, TxId, Zatoshis,
};
use zally_keys::{SealingError, SeedMaterial};
use zally_pczt::PcztError;
use zally_storage::{
    ScanRequest, ShieldTransparentRequest, Sqlite, SqliteOptions, StorageError, TransparentUtxoRow,
    WalletStorage,
};
use zally_wallet::WalletError;
use zcash_client_backend::proto::compact_formats::CompactOrchardAction;
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_transparent::address::Script;

pub(crate) const EMPTY_CHAIN_TIP_HEIGHT: u32 = 110;
pub(crate) const NOTE_MINED_HEIGHT: u32 = EMPTY_CHAIN_TIP_HEIGHT + 1;
/// Last block of the first post-note scan batch, which leaves a checkpoint there. It becomes
/// the PCZT's anchor, at which the note has the ten confirmations an untrusted note needs.
pub(crate) const ANCHOR_HEIGHT: u32 = NOTE_MINED_HEIGHT + 7;
/// Chain tip when the PCZT is created; the wallet scans up to it so the note's shard has no
/// unscanned range.
pub(crate) const PCZT_CHAIN_TIP_HEIGHT: u32 = ANCHOR_HEIGHT + 4;
pub(crate) const TRANSPARENT_FUNDING_TX_ID: [u8; 32] = [0x77; 32];
pub(crate) const TRANSPARENT_UTXO_ZAT: u64 = 1_000_000;
pub(crate) const PAYMENT_ZAT: u64 = 100_000;
/// `z_gettreestate` encoding of an empty commitment-tree frontier.
pub(crate) const EMPTY_FRONTIER: [u8; 3] = [0, 0, 0];

/// A network upgrade that activates while a wallet holds a transaction it already signed.
#[derive(Clone, Copy, Debug)]
pub(crate) enum UpgradeCrossing {
    Nu6_3ToNu7,
    Nu7ToNu8,
}

impl UpgradeCrossing {
    /// Regtest network whose earlier upgrade is active from height 1 and whose later one
    /// activates at `activation_height`.
    pub(crate) fn network(self, activation_height: u32) -> Network {
        match self {
            Self::Nu6_3ToNu7 => regtest_with_nu7_at(activation_height),
            Self::Nu7ToNu8 => regtest_with_nu8_at(activation_height),
        }
    }

    pub(crate) const fn branch_before(self) -> BranchId {
        match self {
            Self::Nu6_3ToNu7 => BranchId::Nu6_3,
            Self::Nu7ToNu8 => BranchId::Nu7,
        }
    }

    pub(crate) const fn branch_after(self) -> BranchId {
        match self {
            Self::Nu6_3ToNu7 => BranchId::Nu7,
            Self::Nu7ToNu8 => BranchId::Nu8,
        }
    }
}

#[allow(
    clippy::expect_used,
    reason = "the activation table is a literal in upgrade order"
)]
pub(crate) fn regtest_with_nu8_at(nu8_activation_height: u32) -> Network {
    let local = LocalNetwork::new(&[
        (zcash_protocol::consensus::NetworkUpgrade::Nu7, 1u32.into()),
        (
            zcash_protocol::consensus::NetworkUpgrade::Nu8,
            nu8_activation_height.into(),
        ),
    ])
    .expect("the Regtest activation table is ordered");
    Network::Regtest(local)
}

#[allow(
    clippy::expect_used,
    reason = "the activation table is a literal in upgrade order"
)]
pub(crate) fn regtest_with_nu7_at(nu7_activation_height: u32) -> Network {
    let local = LocalNetwork::new(&[
        (
            zcash_protocol::consensus::NetworkUpgrade::Nu6_3,
            1u32.into(),
        ),
        (
            zcash_protocol::consensus::NetworkUpgrade::Nu7,
            nu7_activation_height.into(),
        ),
    ])
    .expect("the Regtest activation table is ordered");
    Network::Regtest(local)
}

/// Encoded Sapling address of a key no fixture wallet holds.
pub(crate) fn foreign_sapling_address(network: Network) -> Option<String> {
    let spending_key = sapling::zip32::ExtendedSpendingKey::master(&[7; 32])?;
    let address = spending_key
        .to_diversifiable_full_viewing_key()
        .default_address()
        .1;
    Some(zcash_keys::address::Address::Sapling(Box::new(address)).encode(&network.to_parameters()))
}

pub(crate) fn synthetic_hash(height: u32) -> BlockHash {
    let mut bytes = [0x7a; 32];
    bytes[..4].copy_from_slice(&height.to_le_bytes());
    BlockHash::from_bytes(bytes)
}

pub(crate) fn block(
    height: u32,
    transactions: Vec<CompactTransaction>,
    ironwood_tree_size: u32,
) -> CompactBlockArtifact {
    CompactBlockArtifact {
        height: BlockHeight::from(height),
        block_hash: synthetic_hash(height),
        previous_block_hash: if height == 1 {
            BlockHash::from_bytes([0; 32])
        } else {
            synthetic_hash(height - 1)
        },
        block_time_seconds: height,
        transactions,
        chain_metadata: CompactChainMetadata {
            sapling_commitment_tree_size: 0,
            orchard_commitment_tree_size: 0,
            ironwood_commitment_tree_size: ironwood_tree_size,
        },
    }
}

/// Tree state of the synthetic chain at `height`, while every tree is still empty.
pub(crate) fn empty_tree_state(network: Network, height: u32) -> TreeStateArtifact {
    let empty_frontier = if height == 0 {
        Vec::new()
    } else {
        EMPTY_FRONTIER.to_vec()
    };
    TreeStateArtifact {
        network,
        height: BlockHeight::from(height),
        block_hash: if height == 0 {
            BlockHash::from_bytes([0; 32])
        } else {
            synthetic_hash(height)
        },
        block_time_seconds: height,
        sapling_final_state_bytes: empty_frontier.clone(),
        orchard_final_state_bytes: empty_frontier.clone(),
        ironwood_final_state_bytes: empty_frontier,
    }
}

pub(crate) async fn open_storage(network: Network, temp: &TempDir) -> Result<Sqlite, TestError> {
    let (spend_bytes, output_bytes) = wagyu_zcash_parameters::load_sapling_parameters();
    let spend_path = temp.path().join(zcash_proofs::SAPLING_SPEND_NAME);
    let output_path = temp.path().join(zcash_proofs::SAPLING_OUTPUT_NAME);
    std::fs::write(&spend_path, spend_bytes)?;
    std::fs::write(&output_path, output_bytes)?;
    let storage = Sqlite::new(
        SqliteOptions::for_network(network, temp.path().join("wallet.db"))
            .with_sapling_proving_parameters(spend_path, output_path),
    );
    storage.open_or_create().await?;
    Ok(storage)
}

/// Scans the empty chain up to [`EMPTY_CHAIN_TIP_HEIGHT`].
pub(crate) async fn scan_empty_chain(storage: &Sqlite, network: Network) -> Result<(), TestError> {
    storage
        .update_chain_tip(BlockHeight::from(EMPTY_CHAIN_TIP_HEIGHT))
        .await?;
    // The scanner checkpoints the last block of each batch; one block per batch leaves a
    // proposal anchor at every height.
    for height in 1..=EMPTY_CHAIN_TIP_HEIGHT {
        storage
            .scan_blocks(ScanRequest::new(
                vec![block(height, Vec::new(), 0)],
                BlockHeight::from(height),
                empty_tree_state(network, height - 1),
            ))
            .await?;
    }
    Ok(())
}

pub(crate) async fn open_wallet(
    network: Network,
    temp: &TempDir,
    seed: &SeedMaterial,
) -> Result<(Sqlite, zally_core::AccountId), TestError> {
    let storage = open_storage(network, temp).await?;
    let account_id = storage
        .create_account_for_seed(seed, empty_tree_state(network, 0))
        .await?;
    scan_empty_chain(&storage, network).await?;
    Ok((storage, account_id))
}

/// Shields a mature transparent UTXO and returns the parsed shielding transaction.
pub(crate) async fn shield_into_ironwood(
    storage: &Sqlite,
    account_id: zally_core::AccountId,
    seed: &SeedMaterial,
) -> Result<Transaction, TestError> {
    let address = storage
        .derive_next_address_with_transparent(account_id)
        .await?;
    let transparent = address
        .transparent()
        .copied()
        .ok_or_else(|| TestError::fixture("derived address has no transparent receiver"))?;
    storage
        .record_transparent_utxos(
            None,
            vec![TransparentUtxoRow::new(
                TxId::from_bytes(TRANSPARENT_FUNDING_TX_ID),
                0,
                zatoshis(TRANSPARENT_UTXO_ZAT)?,
                BlockHeight::from(1),
                Script::from(
                    transparent
                        .legacy()
                        .ok_or_else(|| TestError::fixture("the receiver is not a legacy one"))?
                        .script(),
                )
                .0
                .0,
            )],
        )
        .await?;
    let prepared = storage
        .shield_transparent_funds(
            ShieldTransparentRequest::new(account_id, zatoshis(1_000)?),
            seed,
        )
        .await?
        .pop()
        .ok_or_else(|| TestError::fixture("shielding returned no transaction"))?;
    Ok(Transaction::read(
        prepared.raw_bytes.as_slice(),
        BranchId::Nu7,
    )?)
}

/// The compact form of `transaction`'s Ironwood actions, as a chain source would serve it.
pub(crate) fn compact_shielding(
    transaction: &Transaction,
) -> Result<CompactTransaction, TestError> {
    let bundle = transaction
        .ironwood_bundle()
        .ok_or_else(|| TestError::fixture("post-NU6.3 shielding must use the Ironwood pool"))?;
    let ironwood_actions = bundle
        .actions()
        .iter()
        .map(|action| {
            let compact = CompactOrchardAction::from(action);
            Ok(CompactShieldedAction {
                nullifier_bytes: fixed_bytes(compact.nullifier)?,
                commitment_bytes: fixed_bytes(compact.cmx)?,
                ephemeral_key_bytes: fixed_bytes(compact.ephemeral_key)?,
                ciphertext_bytes: fixed_bytes(compact.ciphertext)?,
            })
        })
        .collect::<Result<Vec<_>, TestError>>()?;
    Ok(CompactTransaction {
        index: 1,
        tx_id: TxId::from_bytes(*transaction.txid().as_ref()),
        fee_zat: None,
        sapling_spends: Vec::new(),
        sapling_outputs: Vec::new(),
        orchard_actions: Vec::new(),
        ironwood_actions,
        transparent_inputs: vec![CompactTransparentInput {
            previous_tx_id: TxId::from_bytes(TRANSPARENT_FUNDING_TX_ID),
            previous_output_index: 0,
        }],
        transparent_outputs: Vec::new(),
    })
}

/// `z_gettreestate` encoding of the Ironwood frontier holding `transaction`'s commitments.
pub(crate) fn ironwood_frontier_bytes(transaction: &Transaction) -> Result<Vec<u8>, TestError> {
    let bundle = transaction
        .ironwood_bundle()
        .ok_or_else(|| TestError::fixture("post-NU6.3 shielding must use the Ironwood pool"))?;
    let mut tree =
        incrementalmerkletree::frontier::CommitmentTree::<MerkleHashOrchard, 32>::empty();
    for action in bundle.actions() {
        tree.append(MerkleHashOrchard::from_cmx(action.cmx()))
            .map_err(|()| TestError::fixture("synthetic Ironwood tree is full"))?;
    }
    let mut bytes = Vec::new();
    zcash_primitives::merkle_tree::write_commitment_tree(&tree, &mut bytes)?;
    Ok(bytes)
}

/// A wallet that owns one spendable Ironwood note and has scanned to
/// [`PCZT_CHAIN_TIP_HEIGHT`].
pub(crate) struct IronwoodNoteWallet {
    pub(crate) storage: Sqlite,
    pub(crate) account_id: zally_core::AccountId,
    /// Tree state at [`PCZT_CHAIN_TIP_HEIGHT`], for scanning the blocks above it.
    pub(crate) tip_tree_state: TreeStateArtifact,
    pub(crate) ironwood_tree_size: u32,
}

/// Shields a transparent UTXO into an Ironwood note mined at [`NOTE_MINED_HEIGHT`] and scans
/// to [`PCZT_CHAIN_TIP_HEIGHT`].
pub(crate) async fn wallet_with_ironwood_note(
    network: Network,
    temp: &TempDir,
    seed: &SeedMaterial,
) -> Result<IronwoodNoteWallet, TestError> {
    let (storage, account_id) = open_wallet(network, temp, seed).await?;
    let shielding = shield_into_ironwood(&storage, account_id, seed).await?;
    let (tip_tree_state, ironwood_tree_size) =
        scan_ironwood_note(&storage, network, &shielding).await?;
    Ok(IronwoodNoteWallet {
        storage,
        account_id,
        tip_tree_state,
        ironwood_tree_size,
    })
}

/// Scans the block at [`NOTE_MINED_HEIGHT`] that mines `shielding`, and the empty blocks up
/// to [`PCZT_CHAIN_TIP_HEIGHT`]. Returns the tree state at that tip and the Ironwood tree size.
pub(crate) async fn scan_ironwood_note(
    storage: &Sqlite,
    network: Network,
    shielding: &Transaction,
) -> Result<(TreeStateArtifact, u32), TestError> {
    let compact = compact_shielding(shielding)?;
    let ironwood_tree_size = u32::try_from(compact.ironwood_actions.len())
        .map_err(|_| TestError::fixture("action count overflows u32"))?;
    storage
        .update_chain_tip(BlockHeight::from(PCZT_CHAIN_TIP_HEIGHT))
        .await?;
    let empty_blocks = |heights: std::ops::RangeInclusive<u32>| {
        heights.map(move |height| block(height, Vec::new(), ironwood_tree_size))
    };
    storage
        .scan_blocks(ScanRequest::new(
            std::iter::once(block(NOTE_MINED_HEIGHT, vec![compact], ironwood_tree_size))
                .chain(empty_blocks(NOTE_MINED_HEIGHT + 1..=ANCHOR_HEIGHT))
                .collect(),
            BlockHeight::from(NOTE_MINED_HEIGHT),
            empty_tree_state(network, EMPTY_CHAIN_TIP_HEIGHT),
        ))
        .await?;
    let ironwood_frontier = ironwood_frontier_bytes(shielding)?;
    let mut anchor_state = empty_tree_state(network, ANCHOR_HEIGHT);
    anchor_state.ironwood_final_state_bytes = ironwood_frontier.clone();
    storage
        .scan_blocks(ScanRequest::new(
            empty_blocks(ANCHOR_HEIGHT + 1..=PCZT_CHAIN_TIP_HEIGHT).collect(),
            BlockHeight::from(ANCHOR_HEIGHT + 1),
            anchor_state,
        ))
        .await?;
    let mut tip_tree_state = empty_tree_state(network, PCZT_CHAIN_TIP_HEIGHT);
    tip_tree_state.ironwood_final_state_bytes = ironwood_frontier;
    Ok((tip_tree_state, ironwood_tree_size))
}

pub(crate) fn zatoshis(zat: u64) -> Result<Zatoshis, TestError> {
    Zatoshis::try_from(zat).map_err(|err| TestError::fixture(err.to_string()))
}

pub(crate) fn fixed_bytes<const N: usize>(bytes: Vec<u8>) -> Result<[u8; N], TestError> {
    bytes
        .try_into()
        .map_err(|_| TestError::fixture("compact action field has the wrong length"))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TestError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("PCZT error: {0}")]
    Pczt(#[from] PcztError),
    #[error("sealing error: {0}")]
    Sealing(#[from] SealingError),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
    #[error("fixture error: {0}")]
    Fixture(String),
}

impl TestError {
    pub(crate) fn fixture(reason: impl Into<String>) -> Self {
        Self::Fixture(reason.into())
    }
}

pub(crate) fn nu7_transaction_id(raw_tx: &[u8]) -> TxId {
    Transaction::read(raw_tx, BranchId::Nu7).map_or(TxId::from_bytes([0; 32]), |transaction| {
        TxId::from_bytes(*transaction.txid().as_ref())
    })
}
