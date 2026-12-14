//! `Wallet::list_shielded_receives` names the external address each deposit paid, so a host
//! attributes it through `Wallet::list_exposed_addresses`.
//!
//! Payers outside the wallet pay three addresses it issued, one on each of Sapling, Orchard,
//! and Ironwood, and one Orchard receiver at an index it never issued. The deposits are real
//! encrypted notes in compact blocks the wallet scans. A later block spends the Orchard
//! deposit; a rewind removes every deposit and a rescan restores them. A shielding of the
//! wallet's own funds pays an internal address, which names no issued address.

use incrementalmerkletree::frontier::CommitmentTree;
use orchard::keys::Scope;
use orchard::note::{ExtractedNoteCommitment, NoteVersion, Nullifier, RandomSeed, Rho};
use orchard::note_encryption::{
    IronwoodDomain, IronwoodNoteEncryption, OrchardDomain, OrchardNoteEncryption,
};
use orchard::tree::MerkleHashOrchard;
use zally_chain::{ChainSource as _, ShieldedPool};
use zally_core::{
    BlockHeight, CompactChainMetadata, CompactSaplingOutput, CompactShieldedAction,
    CompactTransaction, TxId,
};
use zally_storage::WalletStorage as _;
use zally_testkit::MockCommitmentTrees;
use zally_wallet::{ExposedAddress, ShieldedReceiveRecord};
use zcash_note_encryption::{Domain as _, NoteEncryption};
use zip32::DiversifierIndex;

use super::reorg_fixtures::{ChainWallet, FixtureError, chain_wallet, funded_chain, sync_to_tip};

const PRE_DEPOSIT_TIP_HEIGHT: u32 = 10;
const DEPOSIT_HEIGHT: u32 = PRE_DEPOSIT_TIP_HEIGHT + 1;
const SPEND_HEIGHT: u32 = DEPOSIT_HEIGHT + 2;
const TIP_HEIGHT: u32 = SPEND_HEIGHT + 2;
/// An index whose big-endian and little-endian encodings differ in every non-zero byte.
const UNISSUED_INDEX: u32 = 0x0001_0203;
const MAX_ADDRESS_ATTEMPTS: usize = 128;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deposits_name_the_issued_address_they_paid() -> Result<(), TestError> {
    let mut deposited = Deposited::mine().await?;
    let receives = deposited.assert_attributed().await?;

    deposited.spend_orchard_deposit().await?;
    assert_eq!(
        deposited.list_receives().await?,
        receives,
        "spending a deposit keeps its record and attribution"
    );

    deposited.rewind_below_deposits(&receives).await?;
    let base = &deposited.base;
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    assert_eq!(
        deposited.list_receives().await?,
        receives,
        "the rescan restores every deposit with the same attribution"
    );
    Ok(())
}

/// A wallet whose issued and unissued addresses third parties paid at [`DEPOSIT_HEIGHT`].
struct Deposited {
    base: ChainWallet,
    orchard_fvk: orchard::keys::FullViewingKey,
    /// Expected `(transaction byte, pool, diversifier index)` of each deposit.
    expected: Vec<(u8, ShieldedPool, DiversifierIndex)>,
    orchard_note: orchard::Note,
    trees: PoolTrees,
}

impl Deposited {
    async fn mine() -> Result<Self, TestError> {
        let base = chain_wallet(PRE_DEPOSIT_TIP_HEIGHT).await?;
        sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
        let issued = issue_addresses(&base).await?;
        let [sapling_payee, orchard_payee, ironwood_payee] = choose_payees(&issued)?;
        let orchard_fvk = derive_orchard_fvk(&base)?;
        let unissued_index = DiversifierIndex::from(UNISSUED_INDEX);
        assert!(
            issued
                .iter()
                .all(|address| address.diversifier_index != unissued_index),
            "the payer's index must be one the host never issued"
        );

        let orchard_deposit = orchard_action(
            orchard_receiver(orchard_payee)?,
            120_000,
            nullifier_bytes(0x12),
            NoteVersion::V2,
        )?;
        let deposits = vec![
            compact_transaction(
                0xd1,
                vec![sapling_output(
                    sapling_receiver(sapling_payee)?,
                    110_000,
                    0x11,
                )?],
                Vec::new(),
                Vec::new(),
            ),
            compact_transaction(0xd2, Vec::new(), vec![orchard_deposit.action], Vec::new()),
            compact_transaction(
                0xd3,
                Vec::new(),
                Vec::new(),
                vec![orchard_deposit_action(
                    orchard_receiver(ironwood_payee)?,
                    0x13,
                    NoteVersion::V3,
                )?],
            ),
            compact_transaction(
                0xd4,
                Vec::new(),
                vec![orchard_deposit_action(
                    orchard_fvk.address_at(unissued_index, Scope::External),
                    0x14,
                    NoteVersion::V2,
                )?],
                Vec::new(),
            ),
        ];
        let mut trees = PoolTrees::default();
        trees.record(&deposits);
        base.chain_handle.mine_transactions(
            BlockHeight::from(DEPOSIT_HEIGHT),
            deposits,
            trees.mock_trees()?,
        );
        base.chain_handle
            .advance_tip(BlockHeight::from(SPEND_HEIGHT - 1));
        sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
        Ok(Self {
            expected: vec![
                (0xd1, ShieldedPool::Sapling, sapling_payee.diversifier_index),
                (0xd2, ShieldedPool::Orchard, orchard_payee.diversifier_index),
                (
                    0xd3,
                    ShieldedPool::Ironwood,
                    ironwood_payee.diversifier_index,
                ),
                (0xd4, ShieldedPool::Orchard, unissued_index),
            ],
            base,
            orchard_fvk,
            orchard_note: orchard_deposit.note,
            trees,
        })
    }

    async fn list_receives(&self) -> Result<Vec<ShieldedReceiveRecord>, TestError> {
        Ok(self
            .base
            .wallet
            .list_shielded_receives(self.base.account_id)
            .await?)
    }

    /// Checks each deposit names the index it paid, and returns the records.
    async fn assert_attributed(&self) -> Result<Vec<ShieldedReceiveRecord>, TestError> {
        let receives = self.list_receives().await?;
        let exposed = self
            .base
            .wallet
            .list_exposed_addresses(self.base.account_id)
            .await?;
        assert_eq!(
            receives.len(),
            self.expected.len(),
            "one record per deposit: {receives:?}"
        );
        for &(tx_byte, pool, index) in &self.expected {
            let record = receive_in(&receives, tx_byte)?;
            assert_eq!(record.pool, pool);
            assert_eq!(
                record.diversifier_index,
                Some(index),
                "deposit {tx_byte:#x}"
            );
            assert!(!record.is_change && !record.spent_our_inputs);
            assert!(
                exposed
                    .iter()
                    .any(|address| address.diversifier_index == index),
                "the paid index {} is listed as exposed",
                u128::from(index)
            );
        }
        let unissued_index = DiversifierIndex::from(UNISSUED_INDEX);
        let paid_unissued = exposed
            .iter()
            .find(|address| address.diversifier_index == unissued_index)
            .ok_or(TestError::Fixture("the unissued address is listed"))?;
        assert_eq!(
            paid_unissued.exposed_at_height,
            Some(BlockHeight::from(DEPOSIT_HEIGHT)),
            "an address first seen by its receipt is exposed at the receipt's height"
        );
        assert_eq!(
            paid_unissued.unified_address.orchard(),
            Some(&self.orchard_fvk.address_at(unissued_index, Scope::External)),
            "the listed address holds the receiver the payer derived"
        );
        Ok(receives)
    }

    /// Mines a block at [`SPEND_HEIGHT`] that reveals the Orchard deposit's nullifier.
    async fn spend_orchard_deposit(&mut self) -> Result<(), TestError> {
        let orchard_deposit_tx_id = TxId::from_bytes([0xd2; 32]);
        assert!(
            self.has_unspent(orchard_deposit_tx_id).await?,
            "the Orchard deposit is unspent before the spending block"
        );
        let spend = orchard_action(
            foreign_orchard_address()?,
            100_000,
            self.orchard_note.nullifier(&self.orchard_fvk).to_bytes(),
            NoteVersion::V2,
        )?;
        let spending = vec![compact_transaction(
            0xe1,
            Vec::new(),
            vec![spend.action],
            Vec::new(),
        )];
        self.trees.record(&spending);
        let base = &self.base;
        base.chain_handle.mine_transactions(
            BlockHeight::from(SPEND_HEIGHT),
            spending,
            self.trees.mock_trees()?,
        );
        base.chain_handle.advance_tip(BlockHeight::from(TIP_HEIGHT));
        sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
        assert!(
            !self.has_unspent(orchard_deposit_tx_id).await?,
            "the scan recorded the Orchard deposit as spent"
        );
        Ok(())
    }

    async fn has_unspent(&self, tx_id: TxId) -> Result<bool, TestError> {
        Ok(self
            .base
            .wallet
            .list_unspent_shielded_notes(self.base.account_id)
            .await?
            .iter()
            .any(|note| note.tx_id == tx_id))
    }

    /// Rewinds the wallet below [`DEPOSIT_HEIGHT`] and checks every deposit left the list.
    async fn rewind_below_deposits(
        &self,
        receives: &[ShieldedReceiveRecord],
    ) -> Result<(), TestError> {
        let base = &self.base;
        let chain_epoch = base.chain.current_epoch().await?;
        let fork_state = base
            .chain
            .tree_state_at(chain_epoch, BlockHeight::from(PRE_DEPOSIT_TIP_HEIGHT))
            .await?;
        let reverted = base.storage.revert_blocks_above(fork_state, None).await?;
        let mut reverted_indices = reverted
            .receives
            .iter()
            .map(|row| row.diversifier_index)
            .collect::<Vec<_>>();
        let mut listed_indices = receives
            .iter()
            .map(|record| record.diversifier_index)
            .collect::<Vec<_>>();
        reverted_indices.sort_by_key(|index| index.map(u128::from));
        listed_indices.sort_by_key(|index| index.map(u128::from));
        assert_eq!(
            reverted_indices, listed_indices,
            "the rewind reports each reverted deposit with its index"
        );
        assert_eq!(
            self.list_receives().await?,
            [] as [ShieldedReceiveRecord; 0],
            "rewound deposits leave the list until a scan mines them again"
        );
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shielding_output_names_no_issued_address() -> Result<(), TestError> {
    let funded = funded_chain(PRE_DEPOSIT_TIP_HEIGHT + 100).await?;
    let base = &funded.base;
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;

    let receives = base.wallet.list_shielded_receives(base.account_id).await?;
    let [shielded] = receives.as_slice() else {
        return Err(TestError::Fixture("one shielded receive"));
    };
    assert_eq!(shielded.tx_id, funded.shielding_tx_id);
    assert!(
        shielded.spent_our_inputs,
        "the wallet funded its own shielding"
    );
    assert_eq!(
        shielded.diversifier_index, None,
        "an output to the account's internal key pays no issued address"
    );
    Ok(())
}

async fn issue_addresses(base: &ChainWallet) -> Result<Vec<ExposedAddress>, TestError> {
    let mut issued = Vec::new();
    let mut has_sapling = false;
    for _ in 0..MAX_ADDRESS_ATTEMPTS {
        let address = base.wallet.derive_next_address(base.account_id).await?;
        let exposed = base
            .wallet
            .list_exposed_addresses(base.account_id)
            .await?
            .into_iter()
            .find(|entry| entry.unified_address == address)
            .ok_or(TestError::Fixture("an issued address is listed"))?;
        // The default shielded request allows indices without a Sapling receiver.
        has_sapling |= address.sapling().is_some();
        issued.push(exposed);
        if issued.len() >= 3 && has_sapling {
            return Ok(issued);
        }
    }
    Err(TestError::Fixture("no issued address supports Sapling"))
}

/// Picks three distinct issued addresses, the first with a Sapling receiver.
fn choose_payees(issued: &[ExposedAddress]) -> Result<[&ExposedAddress; 3], TestError> {
    let sapling_payee = issued
        .iter()
        .find(|address| address.unified_address.sapling().is_some())
        .ok_or(TestError::Fixture(
            "an issued address has a Sapling receiver",
        ))?;
    let mut others = issued
        .iter()
        .filter(|address| address.diversifier_index != sapling_payee.diversifier_index);
    match (others.next(), others.next()) {
        (Some(orchard_payee), Some(ironwood_payee)) => {
            Ok([sapling_payee, orchard_payee, ironwood_payee])
        }
        _ => Err(TestError::Fixture("three distinct issued addresses")),
    }
}

/// A deposit action whose value and nullifier derive from `seed`.
fn orchard_deposit_action(
    recipient: orchard::Address,
    seed: u8,
    version: NoteVersion,
) -> Result<CompactShieldedAction, TestError> {
    Ok(orchard_action(
        recipient,
        u64::from(seed) * 10_000,
        nullifier_bytes(seed),
        version,
    )?
    .action)
}

fn derive_orchard_fvk(base: &ChainWallet) -> Result<orchard::keys::FullViewingKey, TestError> {
    let ufvk = zally_keys::derive_ufvk(base.network, &base.seed, zip32::AccountId::ZERO)
        .map_err(|_| TestError::Fixture("viewing key"))?;
    ufvk.orchard()
        .cloned()
        .ok_or(TestError::Fixture("Orchard viewing key"))
}

fn sapling_receiver(address: &ExposedAddress) -> Result<sapling::PaymentAddress, TestError> {
    address
        .unified_address
        .sapling()
        .copied()
        .ok_or(TestError::Fixture("issued address has a Sapling receiver"))
}

fn orchard_receiver(address: &ExposedAddress) -> Result<orchard::Address, TestError> {
    address
        .unified_address
        .orchard()
        .copied()
        .ok_or(TestError::Fixture("issued address has an Orchard receiver"))
}

fn foreign_orchard_address() -> Result<orchard::Address, TestError> {
    let spending_key: Option<orchard::keys::SpendingKey> =
        orchard::keys::SpendingKey::from_bytes([0x42; 32]).into();
    let spending_key = spending_key.ok_or(TestError::Fixture("foreign spending key"))?;
    Ok(orchard::keys::FullViewingKey::from(&spending_key).address_at(0_u32, Scope::External))
}

fn nullifier_bytes(seed: u8) -> [u8; 32] {
    let mut bytes = [0; 32];
    bytes[0] = seed;
    bytes
}

/// A Sapling output paying `recipient`, encrypted as a payer would.
fn sapling_output(
    recipient: sapling::PaymentAddress,
    amount_zat: u64,
    rseed_byte: u8,
) -> Result<CompactSaplingOutput, TestError> {
    let note = sapling::Note::from_parts(
        recipient,
        sapling::value::NoteValue::from_raw(amount_zat),
        sapling::Rseed::AfterZip212([rseed_byte; 32]),
    );
    let encryption = NoteEncryption::<sapling::note_encryption::SaplingDomain>::new(
        None,
        note.clone(),
        [0; 512],
    );
    Ok(CompactSaplingOutput {
        commitment_bytes: note.cmu().to_bytes(),
        ephemeral_key_bytes: sapling::note_encryption::SaplingDomain::epk_bytes(encryption.epk()).0,
        ciphertext_bytes: compact_ciphertext(encryption.encrypt_note_plaintext().as_ref())?,
    })
}

/// An Orchard or Ironwood action paying `recipient` that reveals `nullifier`.
struct ShieldedAction {
    action: CompactShieldedAction,
    note: orchard::Note,
}

fn orchard_action(
    recipient: orchard::Address,
    amount_zat: u64,
    nullifier: [u8; 32],
    version: NoteVersion,
) -> Result<ShieldedAction, TestError> {
    let nullifier_valid: Option<Nullifier> = Nullifier::from_bytes(&nullifier).into();
    let rho: Option<Rho> = Rho::from_bytes(&nullifier).into();
    let rho = rho
        .filter(|_| nullifier_valid.is_some())
        .ok_or(TestError::Fixture("nullifier is a field element"))?;
    let note = (0..=u8::MAX)
        .find_map(|attempt| {
            let rseed: Option<RandomSeed> = RandomSeed::from_bytes([attempt; 32], &rho).into();
            Option::from(orchard::Note::from_parts(
                recipient,
                orchard::value::NoteValue::from_raw(amount_zat),
                rho,
                rseed?,
                version,
            ))
        })
        .ok_or(TestError::Fixture("a valid note seed"))?;
    let (ephemeral_key, ciphertext) = match version {
        NoteVersion::V2 => {
            let encryption = OrchardNoteEncryption::new(None, note, [0; 512]);
            (
                OrchardDomain::epk_bytes(encryption.epk()).0,
                compact_ciphertext(encryption.encrypt_note_plaintext().as_ref())?,
            )
        }
        NoteVersion::V3 => {
            let encryption = IronwoodNoteEncryption::new(None, note, [0; 512]);
            (
                IronwoodDomain::epk_bytes(encryption.epk()).0,
                compact_ciphertext(encryption.encrypt_note_plaintext().as_ref())?,
            )
        }
    };
    Ok(ShieldedAction {
        action: CompactShieldedAction {
            nullifier_bytes: nullifier,
            commitment_bytes: ExtractedNoteCommitment::from(note.commitment()).to_bytes(),
            ephemeral_key_bytes: ephemeral_key,
            ciphertext_bytes: ciphertext,
        },
        note,
    })
}

fn compact_ciphertext(ciphertext: &[u8]) -> Result<[u8; 52], TestError> {
    ciphertext
        .get(..52)
        .and_then(|prefix| prefix.try_into().ok())
        .ok_or(TestError::Fixture("note ciphertext is too short"))
}

fn compact_transaction(
    tx_byte: u8,
    sapling_outputs: Vec<CompactSaplingOutput>,
    orchard_actions: Vec<CompactShieldedAction>,
    ironwood_actions: Vec<CompactShieldedAction>,
) -> CompactTransaction {
    CompactTransaction {
        index: u64::from(tx_byte & 0x0f),
        tx_id: TxId::from_bytes([tx_byte; 32]),
        fee_zat: None,
        sapling_spends: Vec::new(),
        sapling_outputs,
        orchard_actions,
        ironwood_actions,
        transparent_inputs: Vec::new(),
        transparent_outputs: Vec::new(),
    }
}

fn receive_in(
    receives: &[ShieldedReceiveRecord],
    tx_byte: u8,
) -> Result<&ShieldedReceiveRecord, TestError> {
    receives
        .iter()
        .find(|record| record.tx_id == TxId::from_bytes([tx_byte; 32]))
        .ok_or(TestError::Fixture("a deposit is listed"))
}

/// Note commitment trees of every pool, appended block by block.
#[derive(Default)]
struct PoolTrees {
    sapling: Vec<[u8; 32]>,
    orchard: Vec<[u8; 32]>,
    ironwood: Vec<[u8; 32]>,
}

impl PoolTrees {
    fn record(&mut self, block: &[CompactTransaction]) {
        for transaction in block {
            self.sapling.extend(
                transaction
                    .sapling_outputs
                    .iter()
                    .map(|output| output.commitment_bytes),
            );
            self.orchard.extend(
                transaction
                    .orchard_actions
                    .iter()
                    .map(|action| action.commitment_bytes),
            );
            self.ironwood.extend(
                transaction
                    .ironwood_actions
                    .iter()
                    .map(|action| action.commitment_bytes),
            );
        }
    }

    fn mock_trees(&self) -> Result<MockCommitmentTrees, TestError> {
        Ok(MockCommitmentTrees {
            sapling_frontier_bytes: sapling_frontier(&self.sapling)?,
            orchard_frontier_bytes: orchard_frontier(&self.orchard)?,
            ironwood_frontier_bytes: orchard_frontier(&self.ironwood)?,
            chain_metadata: CompactChainMetadata {
                sapling_commitment_tree_size: tree_size(&self.sapling)?,
                orchard_commitment_tree_size: tree_size(&self.orchard)?,
                ironwood_commitment_tree_size: tree_size(&self.ironwood)?,
            },
        })
    }
}

fn tree_size(commitments: &[[u8; 32]]) -> Result<u32, TestError> {
    u32::try_from(commitments.len()).map_err(|_| TestError::Fixture("tree size overflows u32"))
}

fn sapling_frontier(commitments: &[[u8; 32]]) -> Result<Vec<u8>, TestError> {
    if commitments.is_empty() {
        return Ok(vec![0, 0, 0]);
    }
    let mut tree = CommitmentTree::<sapling::Node, 32>::empty();
    for commitment in commitments {
        let cmu: Option<sapling::note::ExtractedNoteCommitment> =
            sapling::note::ExtractedNoteCommitment::from_bytes(commitment).into();
        let cmu = cmu.ok_or(TestError::Fixture("Sapling commitment"))?;
        tree.append(sapling::Node::from_cmu(&cmu))
            .map_err(|()| TestError::Fixture("Sapling tree is full"))?;
    }
    let mut bytes = Vec::new();
    zcash_primitives::merkle_tree::write_commitment_tree(&tree, &mut bytes)?;
    Ok(bytes)
}

fn orchard_frontier(commitments: &[[u8; 32]]) -> Result<Vec<u8>, TestError> {
    if commitments.is_empty() {
        return Ok(vec![0, 0, 0]);
    }
    let mut tree = CommitmentTree::<MerkleHashOrchard, 32>::empty();
    for commitment in commitments {
        let cmx: Option<ExtractedNoteCommitment> =
            ExtractedNoteCommitment::from_bytes(commitment).into();
        let cmx = cmx.ok_or(TestError::Fixture("Orchard commitment"))?;
        tree.append(MerkleHashOrchard::from_cmx(&cmx))
            .map_err(|()| TestError::Fixture("Orchard tree is full"))?;
    }
    let mut bytes = Vec::new();
    zcash_primitives::merkle_tree::write_commitment_tree(&tree, &mut bytes)?;
    Ok(bytes)
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("fixture error: {0}")]
    Fixture(&'static str),
    #[error(transparent)]
    Setup(#[from] FixtureError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wallet error: {0}")]
    Wallet(#[from] zally_wallet::WalletError),
    #[error("storage error: {0}")]
    Storage(#[from] zally_storage::StorageError),
    #[error("chain source error: {0}")]
    Chain(#[from] zally_chain::ChainSourceError),
}
