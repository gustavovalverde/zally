//! Remote signers of a PCZT that spends Sapling notes of two parties each sign only their own
//! spends, keep every earlier signature, and leave the other party's spends for that party.
//!
//! The PCZT spends account notes in both scopes, a zero-value account note, and another party's
//! note. Proofs use the bundled Sapling parameters, so the round trip needs no parameters on
//! the host.

use std::convert::Infallible;

use incrementalmerkletree::{frontier::CommitmentTree, witness::IncrementalWitness};
use pczt::roles::{
    creator::Creator, io_finalizer::IoFinalizer, prover::Prover, redactor::Redactor as Strip,
    tx_extractor::TransactionExtractor, updater::Updater, verifier::Verifier,
};
use rand::{SeedableRng, rngs::StdRng};
use sapling::{
    MerklePath, Node, PaymentAddress, ProofGenerationKey, Rseed,
    keys::FullViewingKey,
    note::Note,
    value::NoteValue,
    zip32::{DiversifiableFullViewingKey, ExtendedSpendingKey},
};
use zally_core::Network;
use zally_keys::SeedMaterial;
use zally_pczt::{Combiner, PcztBytes, PcztError, Redactor, Signer};
use zcash_keys::keys::UnifiedSpendingKey;
use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, BundlePadding},
    fees::zip317,
};
use zcash_proofs::prover::LocalTxProver;
use zcash_protocol::{memo::MemoBytes, value::Zatoshis};

/// Past the ZIP 212 grace window after Canopy, which PCZT outputs require.
const TARGET_HEIGHT: u32 = 40_000;
const ACCOUNT_EXTERNAL_ZAT: u64 = 60_000;
const FOREIGN_ZAT: u64 = 50_000;
const ACCOUNT_CHANGE_ZAT: u64 = 40_000;
const PAYMENT_ZAT: u64 = 100_000;
/// ZIP 317 fee for four Sapling spends and two outputs.
const FEE_ZAT: u64 = 20_000;
const CHANGE_ZAT: u64 =
    ACCOUNT_EXTERNAL_ZAT + FOREIGN_ZAT + ACCOUNT_CHANGE_ZAT - PAYMENT_ZAT - FEE_ZAT;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_signer_signs_its_own_sapling_spends_and_keeps_earlier_signatures()
-> Result<(), TestError> {
    let network = Network::regtest();
    let account = SaplingParty::new(network, 0x3c)?;
    let foreign = SaplingParty::new(network, 0x7e)?;
    let (original, spends) = two_party_sapling_pczt(network, &account, &foreign)?;
    let redactor = Redactor::new(network);
    let signer = Signer::new(network);

    let foreign_response = signer
        .sign_with_seed(redactor.export_for_signer(&original)?, &foreign.seed)
        .await?;
    let foreign_signed = sapling_spends(&foreign_response)?;
    let foreign_signature = foreign_signed[spends.foreign].signature;
    assert!(foreign_signature.is_some());
    assert!(
        spends
            .account()
            .iter()
            .all(|&index| foreign_signed[index].signature.is_none()),
        "the foreign signer leaves the account's spends unsigned"
    );
    let partially_signed = Combiner::new().combine(vec![original.clone(), foreign_response])?;

    let account_copy = redactor.export_for_signer(&partially_signed)?;
    let copied = sapling_spends(&account_copy)?;
    assert!(
        !copied[spends.foreign].has_witness,
        "a signed spend's witness is redacted"
    );
    assert!(
        spends
            .account()
            .iter()
            .all(|&index| copied[index].has_witness)
    );
    assert!(copied.iter().all(|spend| !spend.has_proof_generation_key));
    let account_response = signer.sign_with_seed(account_copy, &account.seed).await?;
    let account_signed = sapling_spends(&account_response)?;
    assert_eq!(account_signed[spends.foreign].signature, foreign_signature);
    assert!(
        account_signed
            .iter()
            .all(|spend| spend.signature.is_some() && !spend.has_proof_generation_key),
        "the account signs its spends, including the zero-value one, and returns no key"
    );

    let authorized = Combiner::new().combine(vec![partially_signed, account_response])?;
    let signed_again = signer
        .sign_with_seed(redactor.export_for_signer(&authorized)?, &account.seed)
        .await?;
    assert_eq!(
        signatures(&signed_again)?,
        signatures(&authorized)?,
        "signing a fully signed copy changes no signature"
    );
    let authorized = Combiner::new().combine(vec![authorized, signed_again])?;

    let transaction = prove_and_extract(&authorized, &spends, &account, &foreign)?;
    let bundle = transaction
        .sapling_bundle()
        .ok_or_else(|| TestError::fixture("the transaction has no Sapling bundle"))?;
    assert_eq!(bundle.shielded_spends().len(), 4);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signing_the_retained_pczt_twice_keeps_its_signatures() -> Result<(), TestError> {
    let network = Network::regtest();
    let account = SaplingParty::new(network, 0x3c)?;
    let foreign = SaplingParty::new(network, 0x7e)?;
    let (original, _) = two_party_sapling_pczt(network, &account, &foreign)?;
    let signer = Signer::new(network);

    let signed_once = signer
        .sign_with_seed(original.clone(), &account.seed)
        .await?;
    let signed_twice = signer
        .sign_with_seed(signed_once.clone(), &account.seed)
        .await?;

    assert!(
        sapling_spends(&signed_twice)?
            .iter()
            .all(|spend| spend.has_witness),
        "the retained PCZT keeps its witnesses"
    );
    assert_eq!(signatures(&signed_twice)?, signatures(&signed_once)?);
    Combiner::new().combine(vec![original, signed_once, signed_twice])?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_spend_carrying_its_own_key_without_a_witness_is_left_for_its_signer()
-> Result<(), TestError> {
    let network = Network::regtest();
    let account = SaplingParty::new(network, 0x3c)?;
    let foreign = SaplingParty::new(network, 0x7e)?;
    let (original, spends) = two_party_sapling_pczt(network, &account, &foreign)?;
    let copy = Redactor::new(network).export_for_signer(&original)?;
    let foreign_keyed = with_proof_generation_keys(
        &copy,
        &[(spends.foreign, foreign.external_proof_generation_key())],
    )?;
    let foreign_keyed = PcztBytes::from_pczt(
        Strip::new(foreign_keyed.parse()?)
            .redact_sapling_with(|mut sapling| {
                sapling.redact_spend(spends.foreign, |mut spend| spend.clear_witness());
            })
            .finish(),
        network,
    )?;

    let response = Signer::new(network)
        .sign_with_seed(foreign_keyed, &account.seed)
        .await?;

    let response_spends = sapling_spends(&response)?;
    assert_eq!(
        response_spends[spends.foreign],
        SaplingSpendState {
            has_witness: false,
            has_proof_generation_key: true,
            signature: None,
        },
        "the foreign spend keeps its own key and stays unsigned"
    );
    assert!(
        spends
            .account()
            .iter()
            .all(|&index| response_spends[index].signature.is_some())
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_spend_that_does_not_verify_fails_signing() -> Result<(), TestError> {
    let network = Network::regtest();
    let account = SaplingParty::new(network, 0x3c)?;
    let foreign = SaplingParty::new(network, 0x7e)?;
    let signer = Signer::new(network);
    let (original, spends) = two_party_sapling_pczt(network, &account, &foreign)?;

    let (foreign_note_under_account_key, _) = sapling_pczt(
        network,
        vec![(
            account.viewing_key().fvk().clone(),
            foreign.external_note(FOREIGN_ZAT, 4),
        )],
        vec![(foreign.external_address(), FOREIGN_ZAT - 10_000)],
    )?;
    let other_party_key_on_account_note = with_proof_generation_keys(
        &original,
        &[(
            spends.account_external,
            foreign.external_proof_generation_key(),
        )],
    )?;
    let foreign_witness = sapling_witnesses(&original)?
        .get(spends.foreign)
        .cloned()
        .flatten()
        .ok_or_else(|| TestError::fixture("the foreign spend has no witness"))?;
    let account_note_with_foreign_witness = PcztBytes::from_pczt(
        Updater::new(original.parse()?)
            .set_sapling_spend_witnesses([(spends.account_external, foreign_witness)])
            .map_err(|err| TestError::Fixture(format!("{err:?}")))?
            .finish(),
        network,
    )?;

    for (inconsistent, expected) in [
        (foreign_note_under_account_key, "WrongFvkForNote"),
        (other_party_key_on_account_note, "WrongFvkForNote"),
        (account_note_with_foreign_witness, "InvalidNullifier"),
    ] {
        let outcome = signer.sign_with_seed(inconsistent, &account.seed).await;
        assert!(
            matches!(
                &outcome,
                Err(PcztError::UpstreamFailed { reason, is_retryable: false })
                    if reason.contains(expected)
            ),
            "expected {expected}, got {outcome:?}"
        );
    }
    Ok(())
}

struct SaplingParty {
    seed: SeedMaterial,
    spending_key: ExtendedSpendingKey,
}

impl SaplingParty {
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
            spending_key: usk.sapling().clone(),
        })
    }

    fn viewing_key(&self) -> DiversifiableFullViewingKey {
        self.spending_key.to_diversifiable_full_viewing_key()
    }

    fn external_address(&self) -> PaymentAddress {
        self.viewing_key().default_address().1
    }

    fn change_address(&self) -> PaymentAddress {
        self.viewing_key().change_address().1
    }

    fn external_note(&self, amount_zat: u64, rseed_byte: u8) -> Note {
        note_to(self.external_address(), amount_zat, rseed_byte)
    }

    fn external_proof_generation_key(&self) -> ProofGenerationKey {
        self.spending_key.expsk().proof_generation_key()
    }

    fn internal_proof_generation_key(&self) -> Result<ProofGenerationKey, TestError> {
        self.spending_key
            .derive_internal()
            .map(|internal| internal.expsk().proof_generation_key())
            .ok_or_else(|| TestError::fixture("internal key derivation failed"))
    }
}

/// Bundle indices of the shared PCZT's Sapling spends, which the builder shuffles.
struct SaplingSpendIndices {
    account_external: usize,
    foreign: usize,
    account_change: usize,
    account_zero_zat: usize,
}

impl SaplingSpendIndices {
    fn account(&self) -> [usize; 3] {
        [
            self.account_external,
            self.account_change,
            self.account_zero_zat,
        ]
    }
}

/// An IO-finalized PCZT spending an external-scope account note, the foreign party's note, an
/// internal-scope account note, and a zero-value account note.
fn two_party_sapling_pczt(
    network: Network,
    account: &SaplingParty,
    foreign: &SaplingParty,
) -> Result<(PcztBytes, SaplingSpendIndices), TestError> {
    let account_viewing_key = account.viewing_key();
    let (pczt, positions) = sapling_pczt(
        network,
        vec![
            (
                account_viewing_key.fvk().clone(),
                account.external_note(ACCOUNT_EXTERNAL_ZAT, 1),
            ),
            (
                foreign.viewing_key().fvk().clone(),
                foreign.external_note(FOREIGN_ZAT, 2),
            ),
            (
                account_viewing_key.to_internal_fvk(),
                note_to(account.change_address(), ACCOUNT_CHANGE_ZAT, 3),
            ),
            (
                account_viewing_key.fvk().clone(),
                account.external_note(0, 5),
            ),
        ],
        vec![
            (foreign.external_address(), PAYMENT_ZAT),
            (account.change_address(), CHANGE_ZAT),
        ],
    )?;
    let &[account_external, foreign, account_change, account_zero_zat] = positions.as_slice()
    else {
        return Err(TestError::fixture(
            "the shared PCZT has four Sapling spends",
        ));
    };
    Ok((
        pczt,
        SaplingSpendIndices {
            account_external,
            foreign,
            account_change,
            account_zero_zat,
        },
    ))
}

fn note_to(recipient: PaymentAddress, amount_zat: u64, rseed_byte: u8) -> Note {
    recipient.create_note(
        NoteValue::from_raw(amount_zat),
        Rseed::AfterZip212([rseed_byte; 32]),
    )
}

/// Builds and IO-finalizes a Sapling PCZT and returns it with the bundle index of each spend,
/// in the order `spends` lists them.
fn sapling_pczt(
    network: Network,
    spends: Vec<(FullViewingKey, Note)>,
    outputs: Vec<(PaymentAddress, u64)>,
) -> Result<(PcztBytes, Vec<usize>), TestError> {
    let spend_count = spends.len();
    let (anchor, merkle_paths) = spend_witnesses(spends.iter().map(|(_, note)| note))?;
    let mut builder = Builder::new(
        network.to_parameters(),
        zcash_protocol::consensus::BlockHeight::from_u32(TARGET_HEIGHT),
        BuildConfig::Standard {
            sapling_anchor: Some(anchor),
            orchard_anchor: None,
            ironwood_anchor: None,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    for ((viewing_key, note), merkle_path) in spends.into_iter().zip(merkle_paths) {
        builder
            .add_sapling_spend::<Infallible>(viewing_key, note, merkle_path)
            .map_err(|err| TestError::Fixture(err.to_string()))?;
    }
    for (recipient, amount_zat) in outputs {
        builder
            .add_sapling_output::<Infallible>(
                None,
                recipient,
                Zatoshis::const_from_u64(amount_zat),
                MemoBytes::empty(),
            )
            .map_err(|err| TestError::Fixture(err.to_string()))?;
    }
    let built = builder
        .build_for_pczt(StdRng::from_seed([1; 32]), &zip317::FeeRule::standard())
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let positions = (0..spend_count)
        .map(|added| {
            built
                .sapling_meta
                .spend_index(added)
                .ok_or_else(|| TestError::fixture("a Sapling spend has no bundle index"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let created = Creator::build_from_parts(built.pczt_parts)
        .ok_or_else(|| TestError::fixture("builder parts do not form a PCZT"))?;
    let finalized = IoFinalizer::new(created)
        .finalize_io(StdRng::from_seed([2; 32]))
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    Ok((PcztBytes::from_pczt(finalized, network)?, positions))
}

/// Appends every note to one commitment tree and returns its root and each note's path.
fn spend_witnesses<'a>(
    notes: impl Iterator<Item = &'a Note>,
) -> Result<(sapling::Anchor, Vec<MerklePath>), TestError> {
    let mut tree = CommitmentTree::<Node, 32>::empty();
    let mut witnesses: Vec<IncrementalWitness<Node, 32>> = Vec::new();
    for note in notes {
        let leaf = Node::from_cmu(&note.cmu());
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
    let anchor = sapling::Anchor::from(tree.root());
    let paths = witnesses
        .iter()
        .map(|witness| {
            witness
                .path()
                .ok_or_else(|| TestError::fixture("synthetic witness has no path"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((anchor, paths))
}

fn with_proof_generation_keys(
    pczt: &PcztBytes,
    keys: &[(usize, ProofGenerationKey)],
) -> Result<PcztBytes, TestError> {
    let network = pczt.network();
    let keyed = Updater::new(pczt.parse()?)
        .update_sapling_with(|mut updater| {
            for (index, key) in keys {
                updater.update_spend_with(*index, |mut spend| {
                    spend.set_proof_generation_key(key.clone())
                })?;
            }
            Ok(())
        })
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?
        .finish();
    Ok(PcztBytes::from_pczt(keyed, network)?)
}

/// Proves the PCZT with each spend owner's proof-generation key and extracts the transaction,
/// which verifies every proof and signature.
fn prove_and_extract(
    pczt: &PcztBytes,
    spends: &SaplingSpendIndices,
    account: &SaplingParty,
    foreign: &SaplingParty,
) -> Result<zcash_primitives::transaction::Transaction, TestError> {
    let keyed = with_proof_generation_keys(
        pczt,
        &[
            (
                spends.account_external,
                account.external_proof_generation_key(),
            ),
            (spends.foreign, foreign.external_proof_generation_key()),
            (
                spends.account_change,
                account.internal_proof_generation_key()?,
            ),
            (
                spends.account_zero_zat,
                account.external_proof_generation_key(),
            ),
        ],
    )?;
    let (spend_bytes, output_bytes) = wagyu_zcash_parameters::load_sapling_parameters();
    let sapling_prover = LocalTxProver::from_bytes(&spend_bytes, &output_bytes);
    let proven = Prover::new(keyed.parse()?)
        .create_sapling_proofs(StdRng::from_seed([3; 32]), &sapling_prover, &sapling_prover)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?
        .finish();
    let (spend_vk, output_vk) = sapling_prover.verifying_keys();
    TransactionExtractor::new(proven)
        .with_sapling(&spend_vk, &output_vk)
        .extract(StdRng::from_seed([4; 32]))
        .map_err(|err| TestError::Fixture(format!("{err:?}")))
}

#[derive(Debug, PartialEq, Eq)]
struct SaplingSpendState {
    has_witness: bool,
    has_proof_generation_key: bool,
    signature: Option<[u8; 64]>,
}

fn sapling_spends(pczt: &PcztBytes) -> Result<Vec<SaplingSpendState>, TestError> {
    let mut spends = Vec::new();
    Verifier::new(pczt.parse()?)
        .with_sapling::<Infallible, _>(|bundle| {
            spends = bundle
                .spends()
                .iter()
                .map(|spend| SaplingSpendState {
                    has_witness: spend.witness().is_some(),
                    has_proof_generation_key: spend.proof_generation_key().is_some(),
                    signature: spend.spend_auth_sig().map(<[u8; 64]>::from),
                })
                .collect();
            Ok(())
        })
        .map_err(|err| TestError::Fixture(format!("Sapling bundle did not parse: {err:?}")))?;
    Ok(spends)
}

fn signatures(pczt: &PcztBytes) -> Result<Vec<Option<[u8; 64]>>, TestError> {
    Ok(sapling_spends(pczt)?
        .into_iter()
        .map(|spend| spend.signature)
        .collect())
}

fn sapling_witnesses(pczt: &PcztBytes) -> Result<Vec<Option<MerklePath>>, TestError> {
    let mut witnesses = Vec::new();
    Verifier::new(pczt.parse()?)
        .with_sapling::<Infallible, _>(|bundle| {
            witnesses = bundle
                .spends()
                .iter()
                .map(|spend| spend.witness().clone())
                .collect();
            Ok(())
        })
        .map_err(|err| TestError::Fixture(format!("Sapling bundle did not parse: {err:?}")))?;
    Ok(witnesses)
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
