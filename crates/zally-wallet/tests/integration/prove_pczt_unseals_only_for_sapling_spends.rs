//! Seed-free proving refuses a Sapling spend that lacks its proof-generation key, including
//! one whose key was redacted, and `Wallet::prove_pczt` unseals the seed exactly once to
//! prove such a spend.
//!
//! Proving a Sapling output proves every Sapling spend again, so a proven spend whose key was
//! redacted needs the seed too, and the proofs created again keep the PCZT's signatures valid.
//! Seeded proving refuses a spend it cannot key, such as another key's spend or a dummy spend
//! whose key was redacted, before creating any proof, and fails a spend that names the account
//! in one key field and contradicts it in another. A redacted anchor, a spend's missing note
//! material, a witness that does not root to the anchor, or a key that does not match its
//! spend is reported before a missing key, since no seed corrects it, so the wallet never
//! unseals its seed for such a PCZT. Seeded proving leaves a fully proven Sapling bundle as it
//! is, so a redacted key stays redacted.
//!
//! The Sapling PCZTs spend synthetic Sapling notes owned by the account-zero key and, in the
//! mixed-spend PCZT, by another key. The mixed-pool PCZT moves a synthetic transparent coin
//! into Sapling and Orchard outputs. Sapling proof creation needs the proving parameters in
//! the platform-default location; without them, the proving steps stop at
//! `PcztError::ProverUnavailable` after the key checks.

use std::convert::Infallible;

use incrementalmerkletree::{frontier::CommitmentTree, witness::IncrementalWitness};
use orchard::keys::{FullViewingKey as OrchardFullViewingKey, Scope as OrchardScope};
use pczt::roles::{
    creator::Creator,
    io_finalizer::IoFinalizer,
    redactor::{
        Redactor,
        sapling::{SaplingRedactor, SpendRedactor},
    },
    updater::Updater,
};
use rand::{SeedableRng, rngs::StdRng};
use sapling::{
    Node, PaymentAddress, ProofGenerationKey, Rseed,
    builder::{Builder as SaplingBuilder, BundleType as SaplingBundleType},
    note_encryption::Zip212Enforcement,
    value::NoteValue,
    zip32::DiversifiableFullViewingKey,
};
use secp256k1::{PublicKey, SecretKey};
use zally_core::{BlockHeight, Network};
use zally_keys::SeedMaterial;
use zally_pczt::{Extractor, PcztBytes, PcztError, Prover, Signer};
use zally_storage::{Sqlite, SqliteOptions};
use zally_testkit::{MockChainSource, TempWalletPath};
use zally_wallet::{Wallet, WalletError};
use zcash_keys::keys::UnifiedSpendingKey;
use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, BundlePadding},
    fees::zip317,
};
use zcash_protocol::{memo::MemoBytes, value::Zatoshis};
use zcash_transparent::{
    address::TransparentAddress,
    bundle::{OutPoint, TxOut},
};

use super::fixtures::{CountingSealing, with_sapling_witness_replaced};
use super::ironwood_note_fixtures::regtest_with_nu7_at;

const INPUT_ZAT: u64 = 100_000;
const SAPLING_OUTPUT_ZAT: u64 = 40_000;
/// ZIP 317 fee for one transparent input, two Sapling outputs after padding, and two Orchard
/// actions after padding.
const SHIELDING_FEE_ZAT: u64 = 25_000;
const ORCHARD_OUTPUT_ZAT: u64 = INPUT_ZAT - SAPLING_OUTPUT_ZAT - SHIELDING_FEE_ZAT;
/// Past the ZIP 212 grace window after Canopy, which PCZT outputs require.
const TARGET_HEIGHT: u32 = 40_000;
/// Far past [`TARGET_HEIGHT`], so the mixed-pool PCZT is built under NU6.3, whose Orchard
/// circuit can create proofs.
const NU7_ACTIVATION_HEIGHT: u32 = 1_000_000;
/// Each synthetic note's rseed repeats one byte, starting here and counting up.
const FIRST_NOTE_RSEED_BYTE: u8 = 9;

type SpendFieldRedaction = fn(&mut SpendRedactor<'_>);

/// Each removes one spend field that Sapling proof creation reads and no seed restores.
const SPEND_NOTE_MATERIAL_REDACTIONS: [(&str, SpendFieldRedaction); 6] = [
    ("recipient", |spend| spend.clear_recipient()),
    ("value", |spend| spend.clear_value()),
    ("rseed", |spend| spend.clear_rseed()),
    ("rcv", |spend| spend.clear_rcv()),
    ("alpha", |spend| spend.clear_alpha()),
    ("witness", |spend| spend.clear_witness()),
];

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

    let keyed = with_proof_generation_key(
        &unkeyed,
        0,
        usk.sapling()
            .ok_or_else(|| TestError::fixture("the account key lacks a pool"))?
            .expsk()
            .proof_generation_key(),
    )?;
    let redacted = PcztBytes::from_pczt(
        Redactor::new(keyed.parse()?)
            .map_err(|err| TestError::Fixture(format!("{err:?}")))?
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
                    .map_err(|err| TestError::Fixture(format!("{err:?}")))?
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
    let prior_unseal_count = sealing.unseal_attempt_count();

    let outcome = wallet.prove_pczt(&pczt).await;

    assert_eq!(
        sealing.unseal_attempt_count(),
        prior_unseal_count + 1,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proving_a_sapling_output_again_needs_the_proven_spend_key_and_keeps_signatures_valid()
-> Result<(), TestError> {
    let network = Network::regtest();
    let temp = TempWalletPath::create()?;
    let sealing = CountingSealing::new();
    let (wallet, seed) = wallet_with_counted_unsealing(network, &sealing, &temp).await?;
    let usk = account_spending_key(network, &seed)?;
    let pczt_prover = Prover::new(network);
    let signed = Signer::new(network)
        .sign_with_seed(io_finalized(&sapling_spend_pczt(network, &usk)?)?, &seed)
        .await?;
    let proven = match pczt_prover.prove_with_seed(signed, &seed).await {
        Ok(proven) => proven,
        Err(PcztError::ProverUnavailable) => return Ok(()),
        Err(other) => return Err(other.into()),
    };
    let output_unproven = redact_sapling(&proven, |mut sapling| {
        sapling.redact_output(0, |mut output| output.clear_zkproof());
    })?;
    let output_unproven_without_key = redact_sapling(&output_unproven, |mut sapling| {
        sapling.redact_spends(|mut spend| spend.clear_proof_generation_key());
    })?;

    assert!(
        matches!(
            pczt_prover.prove(output_unproven_without_key.clone()).await,
            Err(PcztError::SaplingProofGenerationKeyMissing { spend_index: 0 })
        ),
        "proving the output proves the spend again, which needs its key"
    );
    Extractor::new().extract(pczt_prover.prove(output_unproven).await?)?;

    let prior_unseal_count = sealing.unseal_attempt_count();
    let proven_again = wallet.prove_pczt(&output_unproven_without_key).await?;
    assert_eq!(
        sealing.unseal_attempt_count(),
        prior_unseal_count + 1,
        "the proven spend's key comes from the unsealed seed"
    );
    Extractor::new().extract(proven_again)?;

    let witness_redacted = redact_sapling(&output_unproven_without_key, |mut sapling| {
        sapling.redact_spends(|mut spend| spend.clear_witness());
    })?;
    assert!(
        matches!(
            pczt_prover.prove_with_seed(witness_redacted, &seed).await,
            Err(PcztError::UpstreamFailed {
                is_retryable: false,
                ..
            })
        ),
        "no seed restores the witness the spend's proof needs"
    );
    Ok(())
}

#[tokio::test]
async fn seeded_proving_refuses_another_keys_sapling_spend() -> Result<(), TestError> {
    let network = Network::regtest();
    let account_seed = SeedMaterial::from_raw_bytes(vec![0x3c; 32])?;
    let other_usk = account_spending_key(network, &SeedMaterial::from_raw_bytes(vec![0x5d; 32])?)?;

    let outcome = Prover::new(network)
        .prove_with_seed(sapling_spend_pczt(network, &other_usk)?, &account_seed)
        .await;

    assert!(matches!(
        outcome,
        Err(PcztError::SaplingProofGenerationKeyMissing { spend_index: 0 })
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeded_proving_refuses_a_sapling_spend_that_contradicts_the_account()
-> Result<(), TestError> {
    let network = Network::regtest();
    let temp = TempWalletPath::create()?;
    let sealing = CountingSealing::new();
    let (wallet, seed) = wallet_with_counted_unsealing(network, &sealing, &temp).await?;
    let usk = account_spending_key(network, &seed)?;
    let foreign_usk =
        account_spending_key(network, &SeedMaterial::from_raw_bytes(vec![0x5d; 32])?)?;
    let pczt_prover = Prover::new(network);

    for (case, recipient, authorizer) in [
        (
            "the account's note spent with another key",
            &usk,
            &foreign_usk,
        ),
        (
            "another key's note spent with the account's key",
            &foreign_usk,
            &usk,
        ),
    ] {
        let (contradicting, _) =
            sapling_spends_pczt_authorized_by(network, &[(recipient, authorizer)])?;

        assert!(
            matches!(
                pczt_prover.prove(contradicting.clone()).await,
                Err(PcztError::SaplingProofGenerationKeyMissing { spend_index: 0 })
            ),
            "without the seed, {case} is only missing its key"
        );
        assert!(
            matches!(
                pczt_prover
                    .prove_with_seed(contradicting.clone(), &seed)
                    .await,
                Err(PcztError::UpstreamFailed {
                    is_retryable: false,
                    ..
                })
            ),
            "seeded proving reports that {case} contradicts the account"
        );
        let prior_unseal_count = sealing.unseal_attempt_count();
        assert!(
            matches!(
                wallet.prove_pczt(&contradicting).await,
                Err(WalletError::Pczt(PcztError::UpstreamFailed {
                    is_retryable: false,
                    ..
                }))
            ),
            "the wallet reports that {case} contradicts the account"
        );
        assert_eq!(
            sealing.unseal_attempt_count(),
            prior_unseal_count + 1,
            "only the seed shows that {case} contradicts the account"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proving_reports_a_wrong_spend_key_before_a_missing_key_without_unsealing()
-> Result<(), TestError> {
    let network = Network::regtest();
    let temp = TempWalletPath::create()?;
    let sealing = CountingSealing::new();
    let (wallet, seed) = wallet_with_counted_unsealing(network, &sealing, &temp).await?;
    let usk = account_spending_key(network, &seed)?;
    let foreign_usk =
        account_spending_key(network, &SeedMaterial::from_raw_bytes(vec![0x5d; 32])?)?;
    let (unkeyed, spend_indices) = sapling_spends_pczt(network, &[&usk, &usk])?;
    let &[wrongly_keyed_index, _] = spend_indices.as_slice() else {
        return Err(TestError::fixture("the PCZT has two Sapling spends"));
    };
    let wrongly_keyed = with_proof_generation_key(
        &unkeyed,
        wrongly_keyed_index,
        foreign_usk
            .sapling()
            .ok_or_else(|| TestError::fixture("the account key lacks a pool"))?
            .expsk()
            .proof_generation_key(),
    )?;
    let pczt_prover = Prover::new(network);
    let prior_unseal_count = sealing.unseal_attempt_count();

    assert!(
        matches!(
            pczt_prover.prove(wrongly_keyed.clone()).await,
            Err(PcztError::UpstreamFailed {
                is_retryable: false,
                ..
            })
        ),
        "seed-free proving reports the wrong key before the other spend's missing key"
    );
    assert!(
        matches!(
            pczt_prover
                .prove_with_seed(wrongly_keyed.clone(), &seed)
                .await,
            Err(PcztError::UpstreamFailed {
                is_retryable: false,
                ..
            })
        ),
        "seeded proving reports the wrong key"
    );
    assert!(
        matches!(
            wallet.prove_pczt(&wrongly_keyed).await,
            Err(WalletError::Pczt(PcztError::UpstreamFailed {
                is_retryable: false,
                ..
            }))
        ),
        "the wallet reports the wrong key"
    );
    assert_eq!(
        sealing.unseal_attempt_count(),
        prior_unseal_count,
        "no seed corrects a key the PCZT already carries"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proving_reports_a_witness_past_the_anchor_before_a_missing_key_without_unsealing()
-> Result<(), TestError> {
    let network = Network::regtest();
    let temp = TempWalletPath::create()?;
    let sealing = CountingSealing::new();
    let (wallet, seed) = wallet_with_counted_unsealing(network, &sealing, &temp).await?;
    let usk = account_spending_key(network, &seed)?;
    let original = sapling_spend_pczt(network, &usk)?;
    let [at_anchor, past_anchor] = witnesses_at_and_past_the_anchor(&usk)?;
    let witness_past_anchor = with_sapling_witness_replaced(&original, &at_anchor, &past_anchor)
        .ok_or_else(|| TestError::fixture("the PCZT encodes the spend's witness once"))?;
    let pczt_prover = Prover::new(network);
    let prior_unseal_count = sealing.unseal_attempt_count();

    assert!(
        matches!(
            pczt_prover.prove(witness_past_anchor.clone()).await,
            Err(PcztError::UpstreamFailed {
                is_retryable: false,
                ..
            })
        ),
        "seed-free proving reports the witness before the missing key"
    );
    assert!(
        matches!(
            pczt_prover
                .prove_with_seed(witness_past_anchor.clone(), &seed)
                .await,
            Err(PcztError::UpstreamFailed {
                is_retryable: false,
                ..
            })
        ),
        "seeded proving reports the witness"
    );
    assert!(
        matches!(
            wallet.prove_pczt(&witness_past_anchor).await,
            Err(WalletError::Pczt(PcztError::UpstreamFailed {
                is_retryable: false,
                ..
            }))
        ),
        "the wallet reports the witness"
    );
    assert_eq!(
        sealing.unseal_attempt_count(),
        prior_unseal_count,
        "no seed makes the witness root to the anchor"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proving_reports_missing_spend_note_material_before_a_missing_key_without_unsealing()
-> Result<(), TestError> {
    let network = Network::regtest();
    let temp = TempWalletPath::create()?;
    let sealing = CountingSealing::new();
    let (wallet, seed) = wallet_with_counted_unsealing(network, &sealing, &temp).await?;
    let usk = account_spending_key(network, &seed)?;
    let foreign_usk =
        account_spending_key(network, &SeedMaterial::from_raw_bytes(vec![0x5d; 32])?)?;
    let (unkeyed, spend_indices) = sapling_spends_pczt(network, &[&usk, &foreign_usk])?;
    let &[_, foreign_index] = spend_indices.as_slice() else {
        return Err(TestError::fixture("the mixed PCZT has two Sapling spends"));
    };
    let pczt_prover = Prover::new(network);

    for &spend_index in &spend_indices {
        for (field, clear) in SPEND_NOTE_MATERIAL_REDACTIONS {
            let incomplete = redact_sapling(&unkeyed, |mut sapling| {
                sapling.redact_spend(spend_index, |mut spend| clear(&mut spend));
            })?;
            let prior_unseal_count = sealing.unseal_attempt_count();

            assert!(
                matches!(
                    pczt_prover.prove(incomplete.clone()).await,
                    Err(PcztError::UpstreamFailed {
                        is_retryable: false,
                        ..
                    })
                ),
                "seed-free proving reports spend {spend_index}'s missing {field} first"
            );
            assert!(
                matches!(
                    pczt_prover.prove_with_seed(incomplete.clone(), &seed).await,
                    Err(PcztError::UpstreamFailed {
                        is_retryable: false,
                        ..
                    })
                ),
                "seeded proving reports spend {spend_index}'s missing {field} first"
            );
            assert!(
                matches!(
                    wallet.prove_pczt(&incomplete).await,
                    Err(WalletError::Pczt(PcztError::UpstreamFailed {
                        is_retryable: false,
                        ..
                    }))
                ),
                "the wallet reports spend {spend_index}'s missing {field}"
            );
            assert_eq!(
                sealing.unseal_attempt_count(),
                prior_unseal_count,
                "no seed restores spend {spend_index}'s {field}"
            );
        }
    }

    assert!(
        matches!(
            pczt_prover.prove_with_seed(unkeyed.clone(), &seed).await,
            Err(PcztError::SaplingProofGenerationKeyMissing { spend_index })
                if spend_index == foreign_index
        ),
        "the seed keys the account's spend and leaves the other key's spend without one"
    );
    let prior_unseal_count = sealing.unseal_attempt_count();
    assert!(matches!(
        wallet.prove_pczt(&unkeyed).await,
        Err(WalletError::Pczt(PcztError::SaplingProofGenerationKeyMissing { spend_index }))
            if spend_index == foreign_index
    ));
    assert_eq!(
        sealing.unseal_attempt_count(),
        prior_unseal_count + 1,
        "complete note material leaves only keys to supply, so the wallet unseals its seed"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeded_proving_leaves_a_proven_sapling_bundle_without_its_redacted_keys()
-> Result<(), TestError> {
    let network = Network::regtest();
    let temp = TempWalletPath::create()?;
    let sealing = CountingSealing::new();
    let (wallet, seed) = wallet_with_counted_unsealing(network, &sealing, &temp).await?;
    let pczt_prover = Prover::new(network);
    let unkeyed = sapling_spend_pczt(network, &account_spending_key(network, &seed)?)?;
    let proven = match pczt_prover.prove_with_seed(unkeyed, &seed).await {
        Ok(proven) => proven,
        Err(PcztError::ProverUnavailable) => return Ok(()),
        Err(other) => return Err(other.into()),
    };
    let proven_and_redacted = redact_sapling(&proven, |mut sapling| {
        sapling.redact_spends(|mut spend| spend.clear_proof_generation_key());
    })?;
    assert_ne!(
        proven, proven_and_redacted,
        "seeded proving left the key it supplied on the spend"
    );

    assert_eq!(
        pczt_prover
            .prove_with_seed(proven_and_redacted.clone(), &seed)
            .await?,
        proven_and_redacted,
        "a fully proven Sapling bundle gets no proof-generation key back"
    );
    let prior_unseal_count = sealing.unseal_attempt_count();
    assert_eq!(
        wallet.prove_pczt(&proven_and_redacted).await?,
        proven_and_redacted
    );
    assert_eq!(
        sealing.unseal_attempt_count(),
        prior_unseal_count,
        "a fully proven Sapling bundle needs no seed"
    );
    Ok(())
}

#[tokio::test]
async fn proving_refuses_a_version_6_sapling_bundle_without_its_anchor() -> Result<(), TestError> {
    let network = regtest_with_nu7_at(1);
    let seed = SeedMaterial::from_raw_bytes(vec![0x3c; 32])?;
    let anchorless = redact_sapling(
        &sapling_spend_pczt(network, &account_spending_key(network, &seed)?)?,
        |mut sapling| sapling.clear_anchor(),
    )?;

    assert!(
        matches!(
            Prover::new(network).prove(anchorless).await,
            Err(PcztError::UpstreamFailed {
                is_retryable: false,
                ..
            })
        ),
        "the missing anchor is reported before the missing key, since no seed restores it"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seed_free_proving_proves_orchard_and_sapling_outputs_unless_the_dummy_key_is_redacted()
-> Result<(), TestError> {
    let network = regtest_with_nu7_at(NU7_ACTIVATION_HEIGHT);
    let seed = SeedMaterial::from_raw_bytes(vec![0x3c; 32])?;
    let usk = account_spending_key(network, &seed)?;
    let shielding = shielding_pczt(network, &usk)?;
    let dummy_key_redacted = redact_sapling(&shielding, |mut sapling| {
        sapling.redact_spends(|mut spend| spend.clear_proof_generation_key());
    })?;
    let pczt_prover = Prover::new(network);

    assert!(matches!(
        pczt_prover.prove(dummy_key_redacted.clone()).await,
        Err(PcztError::SaplingProofGenerationKeyMissing { spend_index: 0 })
    ));
    assert!(
        matches!(
            pczt_prover.prove_with_seed(dummy_key_redacted, &seed).await,
            Err(PcztError::SaplingProofGenerationKeyMissing { spend_index: 0 })
        ),
        "no seed derives the key of a dummy spend"
    );

    match pczt_prover.prove(shielding).await {
        Ok(proven) => assert!(
            matches!(pczt_prover.prove(proven.clone()).await, Ok(reproven) if reproven == proven),
            "every Orchard and Sapling proof was created without a seed"
        ),
        Err(PcztError::ProverUnavailable) => {}
        Err(other) => return Err(other.into()),
    }
    Ok(())
}

/// A new wallet whose seed `sealing` holds, and that seed.
async fn wallet_with_counted_unsealing(
    network: Network,
    sealing: &CountingSealing,
    temp: &TempWalletPath,
) -> Result<(Wallet, SeedMaterial), TestError> {
    let (wallet, _, mnemonic) = Wallet::builder(
        network,
        sealing.clone(),
        Sqlite::new(SqliteOptions::for_network(network, temp.db_path())),
    )
    .create(&MockChainSource::new(network), BlockHeight::from(1))
    .await?;
    Ok((wallet, SeedMaterial::from_mnemonic(&mnemonic, "")))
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
    Ok(sapling_spends_pczt(network, &[usk])?.0)
}

/// An unproven PCZT spending one synthetic Sapling note owned by each of `owners`, with no
/// proof-generation key on any spend, paying the first owner.
///
/// Returns the bundle index of each owner's spend, since the builder shuffles spends.
fn sapling_spends_pczt(
    network: Network,
    owners: &[&UnifiedSpendingKey],
) -> Result<(PcztBytes, Vec<usize>), TestError> {
    let spends = owners
        .iter()
        .map(|&owner| (owner, owner))
        .collect::<Vec<_>>();
    sapling_spends_pczt_authorized_by(network, &spends)
}

/// An unproven PCZT like [`sapling_spends_pczt`] whose notes each pay the first key of a pair
/// and are spent with the second key's viewing key, which the builder does not check against
/// the note's recipient.
fn sapling_spends_pczt_authorized_by(
    network: Network,
    key_pairs: &[(&UnifiedSpendingKey, &UnifiedSpendingKey)],
) -> Result<(PcztBytes, Vec<usize>), TestError> {
    let [(payee, _), ..] = key_pairs else {
        return Err(TestError::fixture("a Sapling spend PCZT needs an owner"));
    };
    let spends = key_pairs
        .iter()
        .zip(FIRST_NOTE_RSEED_BYTE..)
        .map(|(&(recipient, authorizer), rseed_byte)| {
            Ok((
                sapling_viewing_key(authorizer)?,
                synthetic_note(recipient, rseed_byte)?,
            ))
        })
        .collect::<Result<Vec<_>, TestError>>()?;
    let mut tree = CommitmentTree::<Node, 32>::empty();
    let mut witnesses: Vec<IncrementalWitness<Node, 32>> = Vec::new();
    for (_, note) in &spends {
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

    let mut builder = Builder::new(
        network.to_parameters(),
        zcash_protocol::consensus::BlockHeight::from_u32(TARGET_HEIGHT),
        BuildConfig::Standard {
            sapling_anchor: Some(tree.root().into()),
            orchard_anchor: None,
            ironwood_anchor: None,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    for ((viewing_key, note), witness) in spends.into_iter().zip(&witnesses) {
        let merkle_path = witness
            .path()
            .ok_or_else(|| TestError::fixture("synthetic witness has no path"))?;
        builder
            .add_sapling_spend::<Infallible>(viewing_key.fvk().clone(), note, merkle_path)
            .map_err(|err| TestError::Fixture(err.to_string()))?;
    }
    // Up to two spends and two outputs after padding.
    let fee_zat = zip317::minimum_fee(
        &network.to_parameters(),
        zcash_protocol::consensus::BlockHeight::from_u32(TARGET_HEIGHT),
    )
    .into_u64();
    let output_zat = INPUT_ZAT * key_pairs.len() as u64 - fee_zat;
    let payee_key = sapling_viewing_key(payee)?;
    builder
        .add_sapling_output::<Infallible>(
            Some(payee_key.fvk().ovk),
            payee_key.default_address().1,
            Zatoshis::from_u64(output_zat).map_err(|err| TestError::Fixture(err.to_string()))?,
            MemoBytes::empty(),
        )
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let built = builder
        .build_for_pczt(StdRng::from_seed([1; 32]), &zip317::FeeRule::standard())
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let spend_indices = (0..key_pairs.len())
        .map(|added| {
            built
                .sapling_meta
                .spend_index(added)
                .ok_or_else(|| TestError::fixture("a Sapling spend has no bundle index"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let pczt = Creator::build_from_parts(built.pczt_parts)
        .map_err(|_| TestError::fixture("builder parts do not form a PCZT"))?;
    Ok((PcztBytes::from_pczt(pczt, network)?, spend_indices))
}

fn sapling_viewing_key(usk: &UnifiedSpendingKey) -> Result<DiversifiableFullViewingKey, TestError> {
    Ok(usk
        .sapling()
        .ok_or_else(|| TestError::fixture("the account key lacks a Sapling key"))?
        .to_diversifiable_full_viewing_key())
}

/// A synthetic Sapling note of [`INPUT_ZAT`] paying `owner`'s default address.
fn synthetic_note(owner: &UnifiedSpendingKey, rseed_byte: u8) -> Result<sapling::Note, TestError> {
    Ok(sapling_viewing_key(owner)?.default_address().1.create_note(
        NoteValue::from_raw(INPUT_ZAT),
        Rseed::AfterZip212([rseed_byte; 32]),
    ))
}

/// The path of [`sapling_spend_pczt`]'s note at the PCZT's anchor, and after another note joined
/// the commitment tree, as a witness updated past the anchor has. The note keeps its position.
fn witnesses_at_and_past_the_anchor(
    owner: &UnifiedSpendingKey,
) -> Result<[sapling::MerklePath; 2], TestError> {
    let mut tree = CommitmentTree::<Node, 32>::empty();
    tree.append(Node::from_cmu(
        &synthetic_note(owner, FIRST_NOTE_RSEED_BYTE)?.cmu(),
    ))
    .map_err(|()| TestError::fixture("synthetic tree is full"))?;
    let mut witness = IncrementalWitness::from_tree(tree)
        .ok_or_else(|| TestError::fixture("synthetic tree has no witness"))?;
    let path = |witness: &IncrementalWitness<Node, 32>| {
        witness
            .path()
            .ok_or_else(|| TestError::fixture("synthetic witness has no path"))
    };
    let at_anchor = path(&witness)?;
    witness
        .append(Node::from_cmu(
            &synthetic_note(owner, FIRST_NOTE_RSEED_BYTE + 1)?.cmu(),
        ))
        .map_err(|()| TestError::fixture("synthetic witness is full"))?;
    Ok([at_anchor, path(&witness)?])
}

fn with_proof_generation_key(
    pczt: &PcztBytes,
    spend_index: usize,
    proof_generation_key: ProofGenerationKey,
) -> Result<PcztBytes, TestError> {
    let keyed = Updater::new(pczt.parse()?)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?
        .update_sapling_with(|mut updater| {
            updater.update_spend_with(spend_index, |mut spend| {
                spend.set_proof_generation_key(proof_generation_key)
            })
        })
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?
        .finish();
    Ok(PcztBytes::from_pczt(keyed, pczt.network())?)
}

/// An unproven PCZT moving a synthetic transparent coin into Sapling and Orchard outputs.
///
/// Both outputs pay `usk`; the Orchard one is change, which NU6.3 Orchard bundles require. The
/// Sapling bundle is padded with a dummy spend, as a creator that always includes a Sapling
/// bundle builds it. The dummy spend carries its own proof-generation key and a witness that
/// does not root to the anchor, which the proof of a zero-valued spend does not constrain.
fn shielding_pczt(network: Network, usk: &UnifiedSpendingKey) -> Result<PcztBytes, TestError> {
    let coin_key = SecretKey::from_secret_bytes([0x11; 32])
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let coin_pubkey = PublicKey::from_secret_key(&coin_key);
    let coin = TxOut::new(
        Zatoshis::const_from_u64(INPUT_ZAT),
        TransparentAddress::from_pubkey(&coin_pubkey)
            .script()
            .into(),
    );
    let sapling_recipient = usk
        .sapling()
        .ok_or_else(|| TestError::fixture("the account key lacks a pool"))?
        .to_diversifiable_full_viewing_key()
        .default_address()
        .1;
    let orchard_viewing_key = OrchardFullViewingKey::from(
        usk.orchard()
            .ok_or_else(|| TestError::fixture("the account key lacks a pool"))?,
    );
    let orchard_recipient = orchard_viewing_key.address_at(0_u32, OrchardScope::Internal);

    let mut builder = Builder::new(
        network.to_parameters(),
        zcash_protocol::consensus::BlockHeight::from_u32(TARGET_HEIGHT),
        BuildConfig::Standard {
            sapling_anchor: Some(sapling::Anchor::empty_tree()),
            orchard_anchor: Some(orchard::Anchor::empty_tree()),
            ironwood_anchor: None,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    builder
        .add_transparent_p2pkh_input(coin_pubkey, OutPoint::new([0x22; 32], 0), coin)
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    builder
        .add_sapling_output::<Infallible>(
            None,
            sapling_recipient,
            Zatoshis::const_from_u64(SAPLING_OUTPUT_ZAT),
            MemoBytes::empty(),
        )
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    builder
        .add_orchard_change_output::<Infallible>(
            orchard_viewing_key,
            None,
            orchard_recipient,
            Zatoshis::const_from_u64(ORCHARD_OUTPUT_ZAT),
            MemoBytes::empty(),
        )
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let built = builder
        .build_for_pczt(StdRng::from_seed([1; 32]), &zip317::FeeRule::standard())
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let mut parts = built.pczt_parts;
    parts.sapling = Some(sapling_output_bundle_with_a_dummy_spend(sapling_recipient)?);
    let pczt = Creator::build_from_parts(parts)
        .map_err(|_| TestError::fixture("builder parts do not form a PCZT"))?;
    Ok(PcztBytes::from_pczt(pczt, network)?)
}

fn sapling_output_bundle_with_a_dummy_spend(
    recipient: PaymentAddress,
) -> Result<sapling::pczt::Bundle, TestError> {
    let mut builder = SaplingBuilder::new(
        Zip212Enforcement::On,
        SaplingBundleType::Transactional {
            bundle_required: true,
        },
        sapling::Anchor::empty_tree(),
    );
    builder
        .add_output(
            None,
            recipient,
            NoteValue::from_raw(SAPLING_OUTPUT_ZAT),
            [0; 512],
        )
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    builder
        .build_for_pczt(StdRng::from_seed([3; 32]))
        .map(|(bundle, _)| bundle)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))
}

fn io_finalized(pczt: &PcztBytes) -> Result<PcztBytes, TestError> {
    let finalized = IoFinalizer::new(pczt.parse()?)
        .finalize_io(StdRng::from_seed([2; 32]))
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    Ok(PcztBytes::from_pczt(finalized, pczt.network())?)
}

fn redact_sapling(
    pczt: &PcztBytes,
    redact: impl FnOnce(SaplingRedactor<'_>),
) -> Result<PcztBytes, TestError> {
    let redacted = Redactor::new(pczt.parse()?)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?
        .redact_sapling_with(redact)
        .finish();
    Ok(PcztBytes::from_pczt(redacted, pczt.network())?)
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
