//! Signers of a PCZT that spends Orchard notes of two parties keep every signature already in
//! it, including their own, so each response combines with the earlier ones.
//!
//! The PCZT spends two account notes and another party's note, and pads its last action with
//! a dummy spend that IO finalization signs. A third seed that owns none of the actions finds
//! nothing to sign, whatever signatures the PCZT already carries.

use std::convert::Infallible;

use incrementalmerkletree::{frontier::CommitmentTree, witness::IncrementalWitness};
use orchard::{
    Address, Anchor, Note,
    keys::{FullViewingKey, Scope},
    note::{ExtractedNoteCommitment, NoteVersion, RandomSeed, Rho},
    tree::{MerkleHashOrchard, MerklePath},
    value::NoteValue,
};
use pczt::roles::{creator::Creator, io_finalizer::IoFinalizer, redactor::Redactor as Strip};
use rand::{SeedableRng, rngs::StdRng};
use zally_core::Network;
use zally_keys::SeedMaterial;
use zally_pczt::{Combiner, PcztBytes, PcztError, Redactor, Signer};
use zcash_keys::keys::UnifiedSpendingKey;
use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, BundlePadding},
    fees::zip317,
};
use zcash_protocol::{memo::MemoBytes, value::Zatoshis};

const TARGET_HEIGHT: u32 = 40_000;
const ACCOUNT_FIRST_ZAT: u64 = 60_000;
const FOREIGN_ZAT: u64 = 50_000;
const ACCOUNT_SECOND_ZAT: u64 = 40_000;
const PAYMENT_ZAT: u64 = 50_000;
const SECOND_PAYMENT_ZAT: u64 = 20_000;
const BYSTANDER_PAYMENT_ZAT: u64 = 10_000;
/// ZIP 317 fee for three Orchard spends and four outputs, which take four actions.
const FEE_ZAT: u64 = 20_000;
const CHANGE_ZAT: u64 = ACCOUNT_FIRST_ZAT + FOREIGN_ZAT + ACCOUNT_SECOND_ZAT
    - PAYMENT_ZAT
    - SECOND_PAYMENT_ZAT
    - BYSTANDER_PAYMENT_ZAT
    - FEE_ZAT;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_signer_keeps_the_orchard_signatures_already_in_the_pczt() -> Result<(), TestError> {
    let network = Network::regtest();
    let parties = Parties::new(network)?;
    let (original, actions) = two_party_orchard_pczt(network, &parties)?;
    let signer = Signer::new(network);
    let finalized = orchard_signatures(&original)?;
    assert!(
        actions
            .dummies
            .iter()
            .all(|&index| finalized[index].is_some()),
        "IO finalization signs the dummy spends"
    );

    let foreign_response = signer
        .sign_with_seed(
            Redactor::new(network).export_for_signer(&original)?,
            &parties.foreign.seed,
        )
        .await?;
    let foreign_signed = orchard_signatures(&foreign_response)?;
    assert!(foreign_signed[actions.foreign].is_some());
    assert!(
        actions
            .account()
            .iter()
            .all(|&index| foreign_signed[index].is_none())
    );

    let account_response = signer
        .sign_with_seed(foreign_response.clone(), &parties.account.seed)
        .await?;
    let response_signatures = orchard_signatures(&account_response)?;
    assert!(response_signatures.iter().all(Option::is_some));
    assert_eq!(
        response_signatures[actions.foreign],
        foreign_signed[actions.foreign]
    );
    for &dummy in &actions.dummies {
        assert_eq!(response_signatures[dummy], finalized[dummy]);
    }

    let mut responses = vec![original.clone(), foreign_response, account_response.clone()];
    for party in [&parties.account, &parties.foreign] {
        let signed_again = signer
            .sign_with_seed(account_response.clone(), &party.seed)
            .await?;
        assert_eq!(
            orchard_signatures(&signed_again)?,
            response_signatures,
            "signing a signed PCZT again changes no signature"
        );
        responses.push(signed_again);
    }
    Combiner::new().combine(responses)?;

    for unowned in [original, account_response] {
        assert!(matches!(
            signer
                .sign_with_seed(unowned, &parties.bystander.seed)
                .await,
            Err(PcztError::NoMatchingKeys)
        ));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsigned_account_action_is_signed_beside_a_kept_signature() -> Result<(), TestError> {
    let network = Network::regtest();
    let parties = Parties::new(network)?;
    let (original, actions) = two_party_orchard_pczt(network, &parties)?;
    let signer = Signer::new(network);
    let signed_once = signer
        .sign_with_seed(original.clone(), &parties.account.seed)
        .await?;
    let first = orchard_signatures(&signed_once)?;
    let missing_second = PcztBytes::from_pczt(
        Strip::new(signed_once.parse()?)
            .redact_orchard_with(|mut orchard| {
                orchard.redact_action(actions.account_second, |mut action| {
                    action.clear_spend_auth_sig();
                });
            })
            .finish(),
        network,
    )?;

    let completed = signer
        .sign_with_seed(missing_second, &parties.account.seed)
        .await?;

    let completed_signatures = orchard_signatures(&completed)?;
    assert_eq!(
        completed_signatures[actions.account_first],
        first[actions.account_first]
    );
    assert!(completed_signatures[actions.account_second].is_some());
    assert!(completed_signatures[actions.foreign].is_none());
    Combiner::new().combine(vec![original, completed])?;
    Ok(())
}

struct OrchardParty {
    seed: SeedMaterial,
    viewing_key: FullViewingKey,
}

impl OrchardParty {
    fn new(network: Network, seed_byte: u8) -> Result<Self, TestError> {
        let seed = SeedMaterial::from_raw_bytes(vec![seed_byte; 32])?;
        let usk = UnifiedSpendingKey::from_seed(
            &network.to_parameters(),
            seed.expose_secret(),
            zip32::AccountId::ZERO,
        )
        .map_err(|err| TestError::Fixture(err.to_string()))?;
        Ok(Self {
            seed,
            viewing_key: FullViewingKey::from(usk.orchard()),
        })
    }

    fn address(&self) -> Address {
        self.viewing_key.address_at(0_u32, Scope::External)
    }

    fn note(&self, zat: u64, seed_byte: u8) -> Result<Note, TestError> {
        let rho = Option::from(Rho::from_bytes(&[seed_byte; 32]))
            .ok_or_else(|| TestError::fixture("rho is not a field element"))?;
        let rseed = Option::from(RandomSeed::from_bytes([seed_byte; 32], &rho))
            .ok_or_else(|| TestError::fixture("rseed is invalid for rho"))?;
        Option::from(Note::from_parts(
            self.address(),
            NoteValue::from_raw(zat),
            rho,
            rseed,
            NoteVersion::V2,
        ))
        .ok_or_else(|| TestError::fixture("note has no commitment"))
    }
}

struct Parties {
    account: OrchardParty,
    foreign: OrchardParty,
    bystander: OrchardParty,
}

impl Parties {
    fn new(network: Network) -> Result<Self, TestError> {
        Ok(Self {
            account: OrchardParty::new(network, 0x3c)?,
            foreign: OrchardParty::new(network, 0x7e)?,
            bystander: OrchardParty::new(network, 0x51)?,
        })
    }
}

/// Bundle indices of the shared PCZT's actions, which the builder shuffles.
struct OrchardActionIndices {
    account_first: usize,
    foreign: usize,
    account_second: usize,
    dummies: Vec<usize>,
}

impl OrchardActionIndices {
    fn account(&self) -> [usize; 2] {
        [self.account_first, self.account_second]
    }
}

/// An IO-finalized PCZT spending two account notes and the foreign party's note.
fn two_party_orchard_pczt(
    network: Network,
    parties: &Parties,
) -> Result<(PcztBytes, OrchardActionIndices), TestError> {
    let spends = vec![
        (
            parties.account.viewing_key.clone(),
            parties.account.note(ACCOUNT_FIRST_ZAT, 1)?,
        ),
        (
            parties.foreign.viewing_key.clone(),
            parties.foreign.note(FOREIGN_ZAT, 2)?,
        ),
        (
            parties.account.viewing_key.clone(),
            parties.account.note(ACCOUNT_SECOND_ZAT, 3)?,
        ),
    ];
    let outputs = [
        (parties.foreign.address(), PAYMENT_ZAT),
        (parties.foreign.address(), SECOND_PAYMENT_ZAT),
        (parties.bystander.address(), BYSTANDER_PAYMENT_ZAT),
        (parties.account.address(), CHANGE_ZAT),
    ];
    let (anchor, merkle_paths) = spend_witnesses(spends.iter().map(|(_, note)| note))?;
    let mut builder = Builder::new(
        network.to_parameters(),
        zcash_protocol::consensus::BlockHeight::from_u32(TARGET_HEIGHT),
        BuildConfig::Standard {
            sapling_anchor: None,
            orchard_anchor: Some(anchor),
            ironwood_anchor: None,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    for ((viewing_key, note), merkle_path) in spends.into_iter().zip(merkle_paths) {
        builder
            .add_orchard_spend::<Infallible>(viewing_key, note, merkle_path)
            .map_err(|err| TestError::Fixture(err.to_string()))?;
    }
    for (recipient, zat) in outputs {
        builder
            .add_orchard_output::<Infallible>(
                None,
                recipient,
                Zatoshis::const_from_u64(zat),
                MemoBytes::empty(),
            )
            .map_err(|err| TestError::Fixture(err.to_string()))?;
    }
    let built = builder
        .build_for_pczt(StdRng::from_seed([1; 32]), &zip317::FeeRule::standard())
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let spend_index = |added: usize| {
        built
            .orchard_meta
            .spend_action_index(added)
            .ok_or_else(|| TestError::fixture("an Orchard spend has no action index"))
    };
    let (account_first, foreign, account_second) =
        (spend_index(0)?, spend_index(1)?, spend_index(2)?);
    let created = Creator::build_from_parts(built.pczt_parts)
        .ok_or_else(|| TestError::fixture("builder parts do not form a PCZT"))?;
    let finalized = IoFinalizer::new(created)
        .finalize_io(StdRng::from_seed([2; 32]))
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    let dummies = (0..finalized.orchard().actions().len())
        .filter(|index| ![account_first, foreign, account_second].contains(index))
        .collect::<Vec<_>>();
    if dummies.is_empty() {
        return Err(TestError::fixture("the shared PCZT has a dummy action"));
    }
    Ok((
        PcztBytes::from_pczt(finalized, network)?,
        OrchardActionIndices {
            account_first,
            foreign,
            account_second,
            dummies,
        },
    ))
}

/// Appends every note to one commitment tree and returns its root and each note's path.
fn spend_witnesses<'a>(
    notes: impl Iterator<Item = &'a Note>,
) -> Result<(Anchor, Vec<MerklePath>), TestError> {
    let mut tree = CommitmentTree::<MerkleHashOrchard, 32>::empty();
    let mut witnesses: Vec<IncrementalWitness<MerkleHashOrchard, 32>> = Vec::new();
    for note in notes {
        let leaf = MerkleHashOrchard::from_cmx(&ExtractedNoteCommitment::from(note.commitment()));
        for witness in &mut witnesses {
            witness
                .append(leaf)
                .map_err(|()| TestError::fixture("synthetic witness is full"))?;
        }
        tree.append(leaf)
            .map_err(|()| TestError::fixture("synthetic tree is full"))?;
        witnesses.push(
            IncrementalWitness::from_tree(tree.clone())
                .ok_or_else(|| TestError::fixture("synthetic tree has no witness"))?,
        );
    }
    let anchor = Anchor::from(tree.root());
    let paths = witnesses
        .iter()
        .map(|witness| {
            witness
                .path()
                .map(MerklePath::from)
                .ok_or_else(|| TestError::fixture("synthetic witness has no path"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((anchor, paths))
}

fn orchard_signatures(pczt: &PcztBytes) -> Result<Vec<Option<[u8; 64]>>, TestError> {
    Ok(pczt
        .parse()?
        .orchard()
        .actions()
        .iter()
        .map(|action| *action.spend().spend_auth_sig())
        .collect())
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("seed error: {0}")]
    Seed(#[from] zally_keys::SeedMaterialError),
    #[error("PCZT error: {0}")]
    Pczt(#[from] PcztError),
    #[error("fixture error: {0}")]
    Fixture(String),
}

impl TestError {
    fn fixture(reason: &str) -> Self {
        Self::Fixture(reason.to_owned())
    }
}
