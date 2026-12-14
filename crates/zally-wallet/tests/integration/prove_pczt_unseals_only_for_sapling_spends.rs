//! Seed-free proving refuses a Sapling spend that lacks its proof-generation key, including
//! one whose key was redacted, and `Wallet::prove_pczt` unseals the seed exactly once to
//! prove such a spend.
//!
//! The PCZT spends a synthetic Sapling note owned by the wallet's account-zero key. Sapling
//! proof creation needs the proving parameters in the platform-default location; without
//! them, the proving steps stop at `PcztError::ProverUnavailable` after the key checks.

use std::convert::Infallible;

use incrementalmerkletree::{frontier::CommitmentTree, witness::IncrementalWitness};
use pczt::roles::{creator::Creator, redactor::Redactor, updater::Updater};
use rand::{SeedableRng, rngs::StdRng};
use sapling::{Node, Rseed, value::NoteValue};
use zally_core::{BlockHeight, Network};
use zally_keys::SeedMaterial;
use zally_pczt::{PcztBytes, PcztError, Prover};
use zally_storage::{Sqlite, SqliteOptions};
use zally_testkit::{MockChainSource, TempWalletPath};
use zally_wallet::{Wallet, WalletError};
use zcash_keys::keys::UnifiedSpendingKey;
use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, BundlePadding},
    fees::zip317,
};
use zcash_protocol::{memo::MemoBytes, value::Zatoshis};

use super::fixtures::CountingSealing;

const INPUT_ZAT: u64 = 100_000;
const OUTPUT_ZAT: u64 = 90_000;
/// Past the ZIP 212 grace window after Canopy, which PCZT outputs require.
const TARGET_HEIGHT: u32 = 40_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seed_free_proving_refuses_a_sapling_spend_without_its_proof_generation_key()
-> Result<(), TestError> {
    let network = Network::regtest();
    let usk = account_spending_key(network, &SeedMaterial::from_raw_bytes(vec![0x3c; 32])?)?;
    let unkeyed = sapling_spend_pczt(network, &usk)?;
    let seed_free_prover = Prover::new(network);

    assert!(matches!(
        seed_free_prover.prove(unkeyed.clone()).await,
        Err(PcztError::SaplingProofGenerationKeyMissing { spend_index: 0 })
    ));

    let keyed = PcztBytes::from_pczt(
        Updater::new(unkeyed.parse()?)
            .update_sapling_with(|mut updater| {
                updater.update_spend_with(0, |mut spend| {
                    spend.set_proof_generation_key(usk.sapling().expsk().proof_generation_key())
                })
            })
            .map_err(|err| TestError::Fixture(format!("{err:?}")))?
            .finish(),
        network,
    )?;
    let redacted = PcztBytes::from_pczt(
        Redactor::new(keyed.parse()?)
            .redact_sapling_with(|mut sapling| {
                sapling.redact_spends(|mut spend| spend.clear_proof_generation_key());
            })
            .finish(),
        network,
    )?;
    assert!(
        matches!(
            seed_free_prover.prove(redacted).await,
            Err(PcztError::SaplingProofGenerationKeyMissing { spend_index: 0 })
        ),
        "a redacted proof-generation key still leaves the spend proof to create"
    );

    match seed_free_prover.prove(keyed).await {
        Ok(proven) => {
            let proven_and_redacted = PcztBytes::from_pczt(
                Redactor::new(proven.parse()?)
                    .redact_sapling_with(|mut sapling| {
                        sapling.redact_spends(|mut spend| spend.clear_proof_generation_key());
                    })
                    .finish(),
                network,
            )?;
            assert!(
                seed_free_prover.prove(proven_and_redacted).await.is_ok(),
                "a proven spend needs no proof-generation key"
            );
        }
        Err(PcztError::ProverUnavailable) => {}
        Err(other) => return Err(other.into()),
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wallet_unseals_its_seed_once_to_prove_a_sapling_spend() -> Result<(), TestError> {
    let network = Network::regtest();
    let temp = TempWalletPath::create()?;
    let sealing = CountingSealing::new();
    let (wallet, account_id, mnemonic) = Wallet::builder(
        network,
        sealing.clone(),
        Sqlite::new(SqliteOptions::for_network(network, temp.db_path())),
    )
    .create(&MockChainSource::new(network), BlockHeight::from(1))
    .await?;
    let usk = account_spending_key(network, &SeedMaterial::from_mnemonic(&mnemonic, ""))?;
    let pczt = sapling_spend_pczt(network, &usk)?;
    let monitor_dir = TempWalletPath::create()?;
    let (monitor, _) = Wallet::ufvk_builder(
        network,
        wallet.export_ufvk(account_id).await?,
        Sqlite::new(SqliteOptions::for_network(network, monitor_dir.db_path())),
    )
    .open_or_create_account(&MockChainSource::new(network), BlockHeight::from(1))
    .await?;
    assert!(matches!(
        monitor.prove_pczt(&pczt).await,
        Err(WalletError::SpendingKeyUnavailable {
            operation: "prove_pczt"
        })
    ));
    let unseal_attempts_before = sealing.unseal_attempt_count();

    let outcome = wallet.prove_pczt(&pczt).await;

    assert_eq!(
        sealing.unseal_attempt_count(),
        unseal_attempts_before + 1,
        "the Sapling spend's proof-generation key comes from the unsealed seed"
    );
    match outcome {
        Ok(proven) => assert!(
            Prover::new(network).prove(proven).await.is_ok(),
            "every proof the PCZT needs was created"
        ),
        Err(WalletError::Pczt(PcztError::ProverUnavailable)) => {}
        Err(other) => return Err(other.into()),
    }
    Ok(())
}

fn account_spending_key(
    network: Network,
    seed: &SeedMaterial,
) -> Result<UnifiedSpendingKey, TestError> {
    UnifiedSpendingKey::from_seed(
        &network.to_parameters(),
        seed.expose_secret(),
        zip32::AccountId::ZERO,
    )
    .map_err(|err| TestError::Fixture(err.to_string()))
}

/// An unproven PCZT spending a synthetic Sapling note owned by `usk`, with no
/// proof-generation key on its spend.
fn sapling_spend_pczt(network: Network, usk: &UnifiedSpendingKey) -> Result<PcztBytes, TestError> {
    let viewing_key = usk.sapling().to_diversifiable_full_viewing_key();
    let recipient = viewing_key.default_address().1;
    let note = recipient.create_note(NoteValue::from_raw(INPUT_ZAT), Rseed::AfterZip212([9; 32]));
    let mut tree = CommitmentTree::<Node, 32>::empty();
    tree.append(Node::from_cmu(&note.cmu()))
        .map_err(|()| TestError::fixture("synthetic tree is full"))?;
    let witness = IncrementalWitness::from_tree(tree)
        .ok_or_else(|| TestError::fixture("synthetic tree has no witness"))?;
    let merkle_path = witness
        .path()
        .ok_or_else(|| TestError::fixture("synthetic witness has no path"))?;

    let mut builder = Builder::new(
        network.to_parameters(),
        zcash_protocol::consensus::BlockHeight::from_u32(TARGET_HEIGHT),
        BuildConfig::Standard {
            sapling_anchor: Some(witness.root().into()),
            orchard_anchor: None,
            ironwood_anchor: None,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    builder
        .add_sapling_spend::<Infallible>(viewing_key.fvk().clone(), note, merkle_path)
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    builder
        .add_sapling_output::<Infallible>(
            Some(*usk.sapling().expsk().ovk()),
            recipient,
            Zatoshis::const_from_u64(OUTPUT_ZAT),
            MemoBytes::empty(),
        )
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let built = builder
        .build_for_pczt(StdRng::from_seed([1; 32]), &zip317::FeeRule::standard())
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let pczt = Creator::build_from_parts(built.pczt_parts)
        .ok_or_else(|| TestError::fixture("builder parts do not form a PCZT"))?;
    Ok(PcztBytes::from_pczt(pczt, network)?)
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("seed error: {0}")]
    Seed(#[from] zally_keys::SeedMaterialError),
    #[error("PCZT error: {0}")]
    Pczt(#[from] PcztError),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
    #[error("fixture error: {0}")]
    Fixture(String),
}

impl TestError {
    fn fixture(reason: &str) -> Self {
        Self::Fixture(reason.to_owned())
    }
}
