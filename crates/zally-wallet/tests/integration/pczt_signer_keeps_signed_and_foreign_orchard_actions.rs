//! Each signer of a two-party Orchard or Ironwood PCZT signs only its own actions.
//!
//! Signers keep every signature already in the PCZT and leave the other party's actions for
//! that party, even when those actions omit their viewing key or randomizer. The PCZT spends two account notes and another party's note, and pads its last action with
//! a dummy spend that IO finalization signs. A third seed that owns none of the actions finds
//! nothing to sign, whatever signatures the PCZT already carries. An action that names the
//! account in one key field and contradicts it in another fails signing instead of being
//! skipped.

use std::convert::Infallible;

use incrementalmerkletree::{frontier::CommitmentTree, witness::IncrementalWitness};
use orchard::{
    Address, Anchor, Note, ValuePool,
    keys::{FullViewingKey, Scope},
    note::{ExtractedNoteCommitment, NoteVersion, RandomSeed, Rho},
    tree::{MerkleHashOrchard, MerklePath},
    value::NoteValue,
};
use pczt::roles::{
    creator::Creator,
    io_finalizer::IoFinalizer,
    redactor::{Redactor as Strip, orchard::ActionRedactor},
    verifier::Verifier,
};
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

use super::ironwood_note_fixtures::regtest_with_nu7_at;

const POOLS: [ValuePool; 2] = [ValuePool::Orchard, ValuePool::Ironwood];
const TARGET_HEIGHT: u32 = 40_000;
/// NU7 activation on the chain that carries Ironwood, far beyond the PCZT's expiry.
const NU7_ACTIVATION_HEIGHT: u32 = 1_000_000;
const ACCOUNT_FIRST_ZAT: u64 = 60_000;
const FOREIGN_ZAT: u64 = 50_000;
const ACCOUNT_SECOND_ZAT: u64 = 40_000;
const PAYMENT_ZAT: u64 = 50_000;
const SECOND_PAYMENT_ZAT: u64 = 20_000;
const BYSTANDER_PAYMENT_ZAT: u64 = 10_000;
/// ZIP 317 fee for three spends and four outputs in one pool, which take four actions.
const FEE_ZAT: u64 = 20_000;
const CHANGE_ZAT: u64 = ACCOUNT_FIRST_ZAT + FOREIGN_ZAT + ACCOUNT_SECOND_ZAT
    - PAYMENT_ZAT
    - SECOND_PAYMENT_ZAT
    - BYSTANDER_PAYMENT_ZAT
    - FEE_ZAT;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_signer_keeps_the_signatures_already_in_the_pczt() -> Result<(), TestError> {
    for pool in POOLS {
        let network = pool_network(pool);
        let parties = Parties::new(network)?;
        let (original, actions) = two_party_pczt(pool, &parties)?;
        let signer = Signer::new(network);
        let finalized = action_signatures(&original, pool)?;
        assert!(
            actions
                .dummies
                .iter()
                .all(|&index| finalized[index].is_some()),
            "{pool:?}: IO finalization signs the dummy spends"
        );

        let foreign_response = signer
            .sign_with_seed(
                Redactor::new(network).export_for_signer(&original)?,
                &parties.foreign.seed,
            )
            .await?;
        let foreign_signed = action_signatures(&foreign_response, pool)?;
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
        let response_signatures = action_signatures(&account_response, pool)?;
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
                action_signatures(&signed_again, pool)?,
                response_signatures,
                "{pool:?}: signing a signed PCZT again changes no signature"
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
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsigned_account_action_is_signed_beside_a_kept_signature() -> Result<(), TestError> {
    for pool in POOLS {
        let network = pool_network(pool);
        let parties = Parties::new(network)?;
        let (original, actions) = two_party_pczt(pool, &parties)?;
        let signer = Signer::new(network);
        let signed_once = signer
            .sign_with_seed(original.clone(), &parties.account.seed)
            .await?;
        let first = action_signatures(&signed_once, pool)?;
        let missing_second =
            redact_action(&signed_once, pool, actions.account_second, |mut action| {
                action.clear_spend_auth_sig();
            })?;

        let completed = signer
            .sign_with_seed(missing_second, &parties.account.seed)
            .await?;

        let completed_signatures = action_signatures(&completed, pool)?;
        assert_eq!(
            completed_signatures[actions.account_first],
            first[actions.account_first]
        );
        assert!(completed_signatures[actions.account_second].is_some());
        assert!(completed_signatures[actions.foreign].is_none());
        Combiner::new().combine(vec![original, completed])?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_action_without_its_viewing_key_or_randomizer_is_left_for_its_signer()
-> Result<(), TestError> {
    let redactions = [
        ActionRedaction {
            omitted: "viewing key",
            redact: |mut action| action.clear_spend_fvk(),
            owner_failure: "MissingFullViewingKey",
        },
        ActionRedaction {
            omitted: "randomizer",
            redact: |mut action| action.clear_spend_alpha(),
            owner_failure: "MissingSpendAuthRandomizer",
        },
        ActionRedaction {
            omitted: "viewing key and randomizer",
            redact: |mut action| {
                action.clear_spend_fvk();
                action.clear_spend_alpha();
            },
            owner_failure: "MissingFullViewingKey",
        },
    ];
    for pool in POOLS {
        let network = pool_network(pool);
        let parties = Parties::new(network)?;
        let (original, actions) = two_party_pczt(pool, &parties)?;
        let signer = Signer::new(network);
        let copy = Redactor::new(network).export_for_signer(&original)?;

        for ActionRedaction {
            omitted,
            redact,
            owner_failure,
        } in redactions
        {
            let redacted = redact_action(&copy, pool, actions.foreign, redact)?;

            let response = signer
                .sign_with_seed(redacted.clone(), &parties.account.seed)
                .await?;
            let signatures = action_signatures(&response, pool)?;
            assert!(
                actions
                    .account()
                    .iter()
                    .all(|&index| signatures[index].is_some()),
                "{pool:?}: the account signs beside a foreign action without its {omitted}"
            );
            assert!(signatures[actions.foreign].is_none());
            Combiner::new().combine(vec![original.clone(), response])?;

            assert!(
                matches!(
                    signer
                        .sign_with_seed(redacted.clone(), &parties.bystander.seed)
                        .await,
                    Err(PcztError::NoMatchingKeys)
                ),
                "{pool:?}: a seed that owns no action finds nothing to sign"
            );

            let owner_outcome = signer.sign_with_seed(redacted, &parties.foreign.seed).await;
            assert!(
                matches!(
                    &owner_outcome,
                    Err(PcztError::UpstreamFailed { reason, is_retryable: false })
                        if reason.contains(owner_failure)
                ),
                "{pool:?}: the owner of an action without its {omitted} expected \
                 {owner_failure}, got {owner_outcome:?}"
            );
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_action_that_contradicts_the_account_fails_signing() -> Result<(), TestError> {
    for pool in POOLS {
        let network = pool_network(pool);
        let parties = Parties::new(network)?;
        let (original, actions) = two_party_pczt(pool, &parties)?;
        let signer = Signer::new(network);
        let account_spend = spend_randomization(&original, pool, actions.account_first)?;
        let foreign_spend = spend_randomization(&original, pool, actions.foreign)?;

        let foreign_key_on_account_note =
            with_replaced_field(&original, account_spend.rk, foreign_spend.rk)?;
        let foreign_key_on_account_recipient = redact_action(
            &foreign_key_on_account_note,
            pool,
            actions.account_first,
            |mut action| action.clear_spend_fvk(),
        )?;
        let account_key_on_foreign_note = with_replaced_field(
            &with_replaced_field(&original, foreign_spend.rk, account_spend.rk)?,
            foreign_spend.alpha,
            account_spend.alpha,
        )?;

        for (contradiction, inconsistent, action) in [
            (
                "another key's randomized key on an account note",
                foreign_key_on_account_note.clone(),
                actions.account_first,
            ),
            (
                "another key's randomized key on an account recipient",
                foreign_key_on_account_recipient,
                actions.account_first,
            ),
            (
                "the account's randomized key on another party's note",
                account_key_on_foreign_note,
                actions.foreign,
            ),
        ] {
            let outcome = signer
                .sign_with_seed(inconsistent, &parties.account.seed)
                .await;
            let expected = format!("action {action} names the account's keys but does not match");
            assert!(
                matches!(
                    &outcome,
                    Err(PcztError::UpstreamFailed { reason, is_retryable: false })
                        if reason.contains(&expected)
                ),
                "{pool:?}: {contradiction} expected {expected:?}, got {outcome:?}"
            );
        }

        let foreign_response = signer
            .sign_with_seed(foreign_key_on_account_note, &parties.foreign.seed)
            .await?;
        let foreign_signed = action_signatures(&foreign_response, pool)?;
        assert!(
            foreign_signed[actions.foreign].is_some(),
            "{pool:?}: the other party still signs its own action"
        );
        assert!(foreign_signed[actions.account_first].is_none());
    }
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
            viewing_key: FullViewingKey::from(
                usk.orchard()
                    .ok_or_else(|| TestError::fixture("the account key lacks a pool"))?,
            ),
        })
    }

    fn address(&self) -> Address {
        self.viewing_key.address_at(0_u32, Scope::External)
    }

    fn note(&self, pool: ValuePool, amount_zat: u64, seed_byte: u8) -> Result<Note, TestError> {
        let rho = Option::from(Rho::from_bytes(&[seed_byte; 32]))
            .ok_or_else(|| TestError::fixture("rho is not a field element"))?;
        let rseed = Option::from(RandomSeed::from_bytes([seed_byte; 32], &rho))
            .ok_or_else(|| TestError::fixture("rseed is invalid for rho"))?;
        let note_version = match pool {
            ValuePool::Orchard => NoteVersion::V2,
            ValuePool::Ironwood => NoteVersion::V3,
        };
        Option::from(Note::from_parts(
            self.address(),
            NoteValue::from_raw(amount_zat),
            rho,
            rseed,
            note_version,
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
struct ActionIndices {
    account_first: usize,
    foreign: usize,
    account_second: usize,
    dummies: Vec<usize>,
}

impl ActionIndices {
    /// Indices of the PCZT's `pool` actions, given the actions of the three spends it adds.
    fn new(
        pczt: &PcztBytes,
        pool: ValuePool,
        [account_first, foreign, account_second]: [usize; 3],
    ) -> Result<Self, TestError> {
        let dummies = (0..action_signatures(pczt, pool)?.len())
            .filter(|index| ![account_first, foreign, account_second].contains(index))
            .collect::<Vec<_>>();
        if dummies.is_empty() {
            return Err(TestError::fixture("the shared PCZT has a dummy action"));
        }
        Ok(Self {
            account_first,
            foreign,
            account_second,
            dummies,
        })
    }

    fn account(&self) -> [usize; 2] {
        [self.account_first, self.account_second]
    }
}

/// Fields removed from another party's action, and the failure its owner then gets.
#[derive(Clone, Copy)]
struct ActionRedaction {
    omitted: &'static str,
    redact: fn(ActionRedactor<'_>),
    owner_failure: &'static str,
}

/// The notes a PCZT spends with their owners' viewing keys, and the payments it makes.
struct Transfers {
    spends: Vec<(FullViewingKey, Note)>,
    outputs: [(Address, u64); 4],
}

/// The spend fields that bind an action's randomized verification key to a spend key.
struct SpendRandomization {
    rk: [u8; 32],
    alpha: [u8; 32],
}

/// Regtest without NU6.3 builds Orchard transactions; Ironwood needs NU6.3.
fn pool_network(pool: ValuePool) -> Network {
    match pool {
        ValuePool::Orchard => Network::regtest(),
        ValuePool::Ironwood => regtest_with_nu7_at(NU7_ACTIVATION_HEIGHT),
    }
}

/// An IO-finalized PCZT whose `pool` bundle spends two account notes and the foreign party's
/// note.
fn two_party_pczt(
    pool: ValuePool,
    parties: &Parties,
) -> Result<(PcztBytes, ActionIndices), TestError> {
    let network = pool_network(pool);
    let Transfers { spends, outputs } = two_party_transfers(pool, parties)?;
    let (anchor, merkle_paths) = spend_witnesses(spends.iter().map(|(_, note)| note))?;
    let (orchard_anchor, ironwood_anchor) = match pool {
        ValuePool::Orchard => (Some(anchor), None),
        ValuePool::Ironwood => (None, Some(anchor)),
    };
    let mut builder = Builder::new(
        network.to_parameters(),
        zcash_protocol::consensus::BlockHeight::from_u32(TARGET_HEIGHT),
        BuildConfig::Standard {
            sapling_anchor: None,
            orchard_anchor,
            ironwood_anchor,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    for ((viewing_key, note), merkle_path) in spends.into_iter().zip(merkle_paths) {
        match pool {
            ValuePool::Orchard => {
                builder.add_orchard_spend::<Infallible>(viewing_key, note, merkle_path)
            }
            ValuePool::Ironwood => {
                builder.add_ironwood_spend::<Infallible>(viewing_key, note, merkle_path)
            }
        }
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    }
    for (recipient, amount_zat) in outputs {
        let amount_zat = Zatoshis::const_from_u64(amount_zat);
        match pool {
            ValuePool::Orchard => builder.add_orchard_output::<Infallible>(
                None,
                recipient,
                amount_zat,
                MemoBytes::empty(),
            ),
            ValuePool::Ironwood => builder.add_ironwood_output::<Infallible>(
                None,
                recipient,
                amount_zat,
                MemoBytes::empty(),
            ),
        }
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    }
    let built = builder
        .build_for_pczt(StdRng::from_seed([1; 32]), &zip317::FeeRule::standard())
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let bundle_meta = match pool {
        ValuePool::Orchard => &built.orchard_meta,
        ValuePool::Ironwood => &built.ironwood_meta,
    };
    let spend_index = |added: usize| {
        bundle_meta
            .spend_action_index(added)
            .ok_or_else(|| TestError::fixture("a spend has no action index"))
    };
    let spend_actions = [spend_index(0)?, spend_index(1)?, spend_index(2)?];
    let created = Creator::build_from_parts(built.pczt_parts)
        .map_err(|_| TestError::fixture("builder parts do not form a PCZT"))?;
    let finalized = PcztBytes::from_pczt(
        IoFinalizer::new(created)
            .finalize_io(StdRng::from_seed([2; 32]))
            .map_err(|err| TestError::Fixture(format!("{err:?}")))?,
        network,
    )?;
    let indices = ActionIndices::new(&finalized, pool, spend_actions)?;
    Ok((finalized, indices))
}

/// Two account notes and the foreign party's note, paying both other parties and returning
/// change to the account.
fn two_party_transfers(pool: ValuePool, parties: &Parties) -> Result<Transfers, TestError> {
    Ok(Transfers {
        spends: vec![
            (
                parties.account.viewing_key.clone(),
                parties.account.note(pool, ACCOUNT_FIRST_ZAT, 1)?,
            ),
            (
                parties.foreign.viewing_key.clone(),
                parties.foreign.note(pool, FOREIGN_ZAT, 2)?,
            ),
            (
                parties.account.viewing_key.clone(),
                parties.account.note(pool, ACCOUNT_SECOND_ZAT, 3)?,
            ),
        ],
        outputs: [
            (parties.foreign.address(), PAYMENT_ZAT),
            (parties.foreign.address(), SECOND_PAYMENT_ZAT),
            (parties.bystander.address(), BYSTANDER_PAYMENT_ZAT),
            (parties.account.address(), CHANGE_ZAT),
        ],
    })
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

fn redact_action(
    pczt: &PcztBytes,
    pool: ValuePool,
    index: usize,
    redact: impl FnOnce(ActionRedactor<'_>),
) -> Result<PcztBytes, TestError> {
    let redactor =
        Strip::new(pczt.parse()?).map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    let redacted = match pool {
        ValuePool::Orchard => {
            redactor.redact_orchard_with(|mut bundle| bundle.redact_action(index, redact))
        }
        ValuePool::Ironwood => {
            redactor.redact_ironwood_with(|mut bundle| bundle.redact_action(index, redact))
        }
    };
    Ok(PcztBytes::from_pczt(redacted.finish(), pczt.network())?)
}

fn spend_randomization(
    pczt: &PcztBytes,
    pool: ValuePool,
    index: usize,
) -> Result<SpendRandomization, TestError> {
    let parsed = pczt.parse()?;
    let mut rk = None;
    let mut alpha = None;
    let read_action = |bundle: &orchard::pczt::Bundle| {
        let action = bundle.actions().get(index);
        rk = action.map(|action| action.spend().rk().clone().into());
        alpha = action.and_then(|action| action.spend().alpha().map(<[u8; 32]>::from));
        Ok(())
    };
    let verifier = Verifier::new(parsed).map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    match pool {
        ValuePool::Orchard => verifier.with_orchard::<Infallible, _>(read_action),
        ValuePool::Ironwood => verifier.with_ironwood::<Infallible, _>(read_action),
    }
    .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    Ok(SpendRandomization {
        rk: rk.ok_or_else(|| TestError::fixture("no action at the index"))?,
        alpha: alpha.ok_or_else(|| TestError::fixture("the spend has no randomizer"))?,
    })
}

/// Replaces the only occurrence of `field` in the serialized PCZT with `replacement`, because
/// no PCZT role sets a spend's randomized verification key or randomizer.
fn with_replaced_field(
    pczt: &PcztBytes,
    field: [u8; 32],
    replacement: [u8; 32],
) -> Result<PcztBytes, TestError> {
    let mut bytes = pczt.as_bytes().to_vec();
    let occurrences = bytes
        .windows(field.len())
        .enumerate()
        .filter(|(_, window)| *window == field)
        .map(|(position, _)| position)
        .collect::<Vec<_>>();
    let [position] = occurrences[..] else {
        return Err(TestError::fixture("the field does not occur exactly once"));
    };
    bytes
        .get_mut(position..position + field.len())
        .ok_or_else(|| TestError::fixture("the field is out of range"))?
        .copy_from_slice(&replacement);
    let replaced = PcztBytes::from_serialized(bytes, pczt.network());
    replaced.parse()?;
    Ok(replaced)
}

fn action_signatures(
    pczt: &PcztBytes,
    pool: ValuePool,
) -> Result<Vec<Option<[u8; 64]>>, TestError> {
    let parsed = pczt.parse()?;
    let mut signatures = Vec::new();
    match pool {
        ValuePool::Orchard => {
            Verifier::new(parsed)
                .map_err(|err| TestError::Fixture(format!("{err:?}")))?
                .with_orchard::<Infallible, _>(|bundle| {
                    signatures.extend(
                        bundle
                            .actions()
                            .iter()
                            .map(|action| action.spend().spend_auth_sig().as_ref().map(Into::into)),
                    );
                    Ok(())
                })
                .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
        }
        ValuePool::Ironwood => {
            signatures.extend(
                parsed
                    .ironwood()
                    .actions()
                    .iter()
                    .map(|action| *action.spend().spend_auth_sig()),
            );
        }
    }
    Ok(signatures)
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
