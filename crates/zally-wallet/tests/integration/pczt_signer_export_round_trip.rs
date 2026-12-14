//! A remote signer receives only a redacted copy of a wallet PCZT, and the wallet keeps the
//! original.
//!
//! The signed copy combines back into the original before the wallet proves, extracts, and
//! submits, and only the original can release the wallet's input locks.
//!
//! The wallet runs on the [`ironwood_note_fixtures`](super::ironwood_note_fixtures) chain, or
//! on the [`reorg_fixtures`](super::reorg_fixtures) chain to spend a Sapling note. The remote
//! signer is simulated with [`Signer`] over the same seed. Sapling proof creation needs the
//! proving parameters in the platform-default location; without them, the Sapling round trip
//! stops at `PcztError::ProverUnavailable` after signing and combining.

use std::convert::Infallible;

use pczt::roles::verifier::Verifier;
use tempfile::TempDir;
use zally_core::{BlockHeight, Network, PaymentRecipient};
use zally_keys::{SeedMaterial, SeedSealing as _};
use zally_pczt::{Combiner, PcztBytes, PcztError, Redactor, Signer, Updater};
use zally_storage::{StorageError, WalletStorage};
use zally_testkit::{InMemorySealing, MockSubmitter};
use zally_wallet::{ProposalPlan, Wallet, WalletError};

use super::ironwood_note_fixtures::{
    IronwoodNoteWallet, PAYMENT_ZAT, PCZT_CHAIN_TIP_HEIGHT, TestError, nu7_transaction_id,
    regtest_with_nu7_at, wallet_with_ironwood_note, zatoshis,
};
use super::reorg_fixtures::{
    FixtureError, FundedChain, funded_chain, parsed_transaction_id, sync_to_tip,
};

/// Past the ZIP 212 grace window that follows Canopy at height 1, so a PCZT can carry the
/// Sapling outputs that pad a Sapling spend.
const SAPLING_PRE_FUNDING_TIP_HEIGHT: u32 = 32_300;
/// Tip at which the funded Sapling note has the confirmations a payment needs.
const SAPLING_SPEND_TIP_HEIGHT: u32 = SAPLING_PRE_FUNDING_TIP_HEIGHT + 20;

struct RemoteSignerFixture {
    network: Network,
    seed: SeedMaterial,
    wallet: Wallet,
    payment: ProposalPlan,
    _temp: TempDir,
}

async fn wallet_with_spendable_note() -> Result<RemoteSignerFixture, TestError> {
    let network = regtest_with_nu7_at(1);
    let temp = TempDir::new()?;
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    let IronwoodNoteWallet {
        storage,
        account_id,
        ..
    } = wallet_with_ironwood_note(network, &temp, &seed).await?;
    let tip = BlockHeight::from(PCZT_CHAIN_TIP_HEIGHT);
    storage.record_chain_tips(tip, tip).await?;
    let sealing = InMemorySealing::new();
    sealing.seal_seed(&seed).await?;
    let (wallet, _) = Wallet::builder(network, sealing, storage.clone())
        .open()
        .await?;
    let payment = ProposalPlan::conventional(
        account_id,
        PaymentRecipient::UnifiedAddress {
            encoded: storage
                .derive_next_address(account_id)
                .await?
                .encode(&network.to_parameters()),
            network,
        },
        zatoshis(PAYMENT_ZAT)?,
        None,
    );
    Ok(RemoteSignerFixture {
        network,
        seed,
        wallet,
        payment,
        _temp: temp,
    })
}

async fn wallet_with_spendable_sapling_note() -> Result<(FundedChain, ProposalPlan), TestError> {
    let funded = funded_chain(SAPLING_PRE_FUNDING_TIP_HEIGHT)
        .await
        .map_err(|err: FixtureError| TestError::fixture(err.to_string()))?;
    let base = &funded.base;
    base.chain_handle
        .advance_tip(BlockHeight::from(SAPLING_SPEND_TIP_HEIGHT));
    sync_to_tip(&base.wallet, base.chain.as_ref())
        .await
        .map_err(|err: FixtureError| TestError::fixture(err.to_string()))?;
    let payment = ProposalPlan::conventional(
        base.account_id,
        PaymentRecipient::UnifiedAddress {
            encoded: base
                .storage
                .derive_next_address(base.account_id)
                .await?
                .encode(&base.network.to_parameters()),
            network: base.network,
        },
        zatoshis(PAYMENT_ZAT)?,
        None,
    );
    Ok((funded, payment))
}

async fn remote_sign(
    network: Network,
    signer_copy: PcztBytes,
    seed: &SeedMaterial,
) -> Result<PcztBytes, PcztError> {
    let received = PcztBytes::from_serialized(signer_copy.into_bytes(), network);
    Signer::new(network).sign_with_seed(received, seed).await
}

#[derive(Debug, PartialEq, Eq)]
struct SaplingSpendFields {
    has_witness: bool,
    has_proof_generation_key: bool,
    is_signed: bool,
}

fn sapling_spend_fields(pczt: &PcztBytes) -> Result<Vec<SaplingSpendFields>, TestError> {
    let mut fields = Vec::new();
    Verifier::new(pczt.parse()?)
        .with_sapling::<Infallible, _>(|bundle| {
            fields = bundle
                .spends()
                .iter()
                .map(|spend| SaplingSpendFields {
                    has_witness: spend.witness().is_some(),
                    has_proof_generation_key: spend.proof_generation_key().is_some(),
                    is_signed: spend.spend_auth_sig().is_some(),
                })
                .collect();
            Ok(())
        })
        .map_err(|err| TestError::fixture(format!("Sapling bundle did not parse: {err:?}")))?;
    Ok(fields)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_signer_authorizes_a_funded_sapling_spend() -> Result<(), TestError> {
    let (funded, payment) = wallet_with_spendable_sapling_note().await?;
    let base = &funded.base;
    let network = base.network;
    let original = base.wallet.propose_pczt(payment, None).await?;
    let original_view = original.parse()?;
    assert_ne!(original_view.sapling().spends().len(), 0);
    assert_ne!(
        original_view.ironwood().actions().len(),
        0,
        "the payment and its change pair Sapling spends with Ironwood actions"
    );

    let locally_signed = base.wallet.sign_pczt(&original).await?;
    assert!(
        sapling_spend_fields(&locally_signed)?
            .iter()
            .all(|spend| spend.is_signed && !spend.has_proof_generation_key),
        "the wallet signs a Sapling spend before proving it"
    );

    let signer_copy = Redactor::new(network).export_for_signer(&original)?;
    let unsigned_spend = SaplingSpendFields {
        has_witness: true,
        has_proof_generation_key: false,
        is_signed: false,
    };
    assert!(
        sapling_spend_fields(&signer_copy)?
            .iter()
            .all(|spend| *spend == unsigned_spend),
        "the copy keeps the witness the signer needs to verify a nullifier, and no key"
    );
    for action in signer_copy.parse()?.ironwood().actions() {
        assert!(action.spend().witness().is_none());
        assert!(action.spend().dummy_sk().is_none());
    }

    let foreign_seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    assert!(matches!(
        remote_sign(network, signer_copy.clone(), &foreign_seed).await,
        Err(PcztError::NoMatchingKeys)
    ));

    let signer_response = remote_sign(network, signer_copy, &base.seed).await?;
    let signed_spend = SaplingSpendFields {
        is_signed: true,
        ..unsigned_spend
    };
    assert!(
        sapling_spend_fields(&signer_response)?
            .iter()
            .all(|spend| *spend == signed_spend),
        "the signer derives its own proof-generation key and does not return it"
    );

    let authorized = Combiner::new().combine(vec![original, signer_response])?;
    let proven = match base.wallet.prove_pczt(&authorized).await {
        Ok(proven) => proven,
        Err(WalletError::Pczt(PcztError::ProverUnavailable)) => return Ok(()),
        Err(other) => return Err(other.into()),
    };
    let signed_view = Redactor::new(network).export_for_signer(&proven)?;
    assert!(
        sapling_spend_fields(&signed_view)?
            .iter()
            .all(|spend| spend.is_signed && !spend.has_witness && !spend.has_proof_generation_key),
        "a signed Sapling spend keeps neither its witness nor its key in the copy"
    );
    let submissions = funded.submitter.handle();
    let submitted_before = submissions.submitted_bytes().len();
    let outcome = base
        .wallet
        .extract_and_submit_pczt(&proven, funded.submitter.as_ref())
        .await?;

    let submitted = submissions.submitted_bytes();
    assert_eq!(submitted.len(), submitted_before + 1);
    assert_eq!(
        submitted.last().map(|raw| parsed_transaction_id(raw)),
        Some(outcome.tx_id())
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sapling_spend_proven_before_signing_is_not_exported() -> Result<(), TestError> {
    let (funded, payment) = wallet_with_spendable_sapling_note().await?;
    let base = &funded.base;
    let original = base.wallet.propose_pczt(payment, None).await?;
    let proven = match base.wallet.prove_pczt(&original).await {
        Ok(proven) => proven,
        Err(WalletError::Pczt(PcztError::ProverUnavailable)) => return Ok(()),
        Err(other) => return Err(other.into()),
    };

    assert!(matches!(
        Redactor::new(base.network).export_for_signer(&proven),
        Err(PcztError::SaplingSpendAlreadyProven { spend_index: 0 })
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_signature_combines_into_the_retained_pczt_and_submits() -> Result<(), TestError> {
    let RemoteSignerFixture {
        network,
        seed,
        wallet,
        payment,
        _temp,
    } = wallet_with_spendable_note().await?;
    let original = wallet.propose_pczt(payment, None).await?;
    let retained_bytes = original.as_bytes().to_vec();

    let signer_copy = Redactor::new(network).export_for_signer(&original)?;
    assert_eq!(original.as_bytes(), retained_bytes.as_slice());
    assert!(!original.parse()?.global().proprietary().is_empty());

    let exported_view = signer_copy.parse()?;
    assert!(
        exported_view.global().proprietary().is_empty(),
        "the copy carries neither the lock-owner token nor proposal metadata"
    );
    assert_ne!(exported_view.ironwood().actions().len(), 0);
    for action in exported_view.ironwood().actions() {
        assert!(action.spend().witness().is_none());
        assert!(action.spend().dummy_sk().is_none());
        assert!(action.spend().proprietary().is_empty());
        assert!(action.output().proprietary().is_empty());
    }
    assert!(
        exported_view
            .sapling()
            .outputs()
            .iter()
            .all(|output| output.proprietary().is_empty())
    );
    assert!(
        exported_view
            .transparent()
            .outputs()
            .iter()
            .all(|output| output.proprietary().is_empty())
    );

    let signer_response = remote_sign(network, signer_copy, &seed).await?;
    let authorized = Combiner::new().combine(vec![original, signer_response])?;
    assert!(!authorized.parse()?.global().proprietary().is_empty());
    let proven = wallet.prove_pczt(&authorized).await?;
    // Isolate missing wallet metadata from missing proofs or signatures.
    let signed_view = Redactor::new(network).export_for_signer(&proven)?;
    assert!(matches!(
        wallet.extract_pczt(&signed_view).await,
        Err(WalletError::Storage(StorageError::SqliteFailed { .. }))
    ));
    let submitter = MockSubmitter::accepting(network).with_tx_id_derivation(nu7_transaction_id);
    let submissions = submitter.handle();
    let outcome = wallet.extract_and_submit_pczt(&proven, &submitter).await?;

    let received = submissions.submitted_bytes();
    assert_eq!(received.len(), 1);
    assert_eq!(
        received.first().map(|raw| nu7_transaction_id(raw)),
        Some(outcome.tx_id())
    );
    Ok(())
}

fn ironwood_signatures(pczt: &PcztBytes) -> Result<Vec<Option<[u8; 64]>>, TestError> {
    Ok(pczt
        .parse()?
        .ironwood()
        .actions()
        .iter()
        .map(|action| *action.spend().spend_auth_sig())
        .collect())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signing_an_ironwood_pczt_again_keeps_its_signatures() -> Result<(), TestError> {
    let RemoteSignerFixture {
        network,
        seed,
        wallet,
        payment,
        _temp,
    } = wallet_with_spendable_note().await?;
    let original = wallet.propose_pczt(payment, None).await?;
    let redactor = Redactor::new(network);

    let locally_signed = wallet.sign_pczt(&original).await?;
    let locally_signed_again = wallet.sign_pczt(&locally_signed).await?;
    assert_eq!(
        ironwood_signatures(&locally_signed_again)?,
        ironwood_signatures(&locally_signed)?
    );
    Combiner::new().combine(vec![original.clone(), locally_signed, locally_signed_again])?;

    let first_response =
        remote_sign(network, redactor.export_for_signer(&original)?, &seed).await?;
    let first_signatures = ironwood_signatures(&first_response)?;
    assert!(first_signatures.len() >= 2);
    assert!(first_signatures.iter().all(Option::is_some));
    let repeated_response = remote_sign(network, first_response.clone(), &seed).await?;
    assert_eq!(ironwood_signatures(&repeated_response)?, first_signatures);

    let authorized = Combiner::new().combine(vec![original, first_response, repeated_response])?;
    let authorized_copy = redactor.export_for_signer(&authorized)?;
    let foreign_seed = SeedMaterial::from_raw_bytes(vec![0x3c; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    assert!(
        matches!(
            remote_sign(network, authorized_copy.clone(), &foreign_seed).await,
            Err(PcztError::NoMatchingKeys)
        ),
        "the account's and the dummy actions' signatures authorize nothing for another seed"
    );
    let authorized_copy_response = remote_sign(network, authorized_copy, &seed).await?;
    assert_eq!(
        ironwood_signatures(&authorized_copy_response)?,
        first_signatures
    );
    let authorized = Combiner::new().combine(vec![authorized, authorized_copy_response])?;

    let proven = wallet.prove_pczt(&authorized).await?;
    let submitter = MockSubmitter::accepting(network).with_tx_id_derivation(nu7_transaction_id);
    let outcome = wallet.extract_and_submit_pczt(&proven, &submitter).await?;
    assert_eq!(
        submitter
            .handle()
            .submitted_bytes()
            .first()
            .map(|raw| nu7_transaction_id(raw)),
        Some(outcome.tx_id())
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_retained_pczt_releases_its_inputs() -> Result<(), TestError> {
    let RemoteSignerFixture {
        network,
        wallet,
        payment,
        _temp,
        ..
    } = wallet_with_spendable_note().await?;
    let original = wallet.propose_pczt(payment.clone(), None).await?;
    let signer_copy = Redactor::new(network).export_for_signer(&original)?;

    assert!(matches!(
        wallet.abandon_pczt(&signer_copy).await,
        Err(WalletError::Storage(StorageError::PcztLockOwnerMissing))
    ));
    assert!(
        wallet.propose_pczt(payment.clone(), None).await.is_err(),
        "the original still holds the wallet's only note"
    );

    wallet.abandon_pczt(&original).await?;
    wallet.propose_pczt(payment, None).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicting_or_malformed_signer_responses_are_rejected() -> Result<(), TestError> {
    let RemoteSignerFixture {
        network,
        seed,
        wallet,
        payment,
        _temp,
    } = wallet_with_spendable_note().await?;
    let first = wallet.propose_pczt(payment.clone(), None).await?;
    let first_signed = remote_sign(
        network,
        Redactor::new(network).export_for_signer(&first)?,
        &seed,
    )
    .await?;
    wallet.abandon_pczt(&first).await?;
    let second = wallet.propose_pczt(payment, None).await?;
    let combiner = Combiner::new();

    assert!(
        matches!(
            combiner.combine(vec![second.clone(), first_signed.clone()]),
            Err(PcztError::CombineConflict { .. })
        ),
        "a signature over another PCZT does not combine"
    );

    let second_signed = remote_sign(
        network,
        Redactor::new(network).export_for_signer(&second)?,
        &seed,
    )
    .await?;
    let altered_expiry = Updater::new(second_signed.clone())
        .with_global_expiry_height(PCZT_CHAIN_TIP_HEIGHT + 2)
        .finish()?;
    assert!(
        matches!(
            combiner.combine(vec![second.clone(), altered_expiry]),
            Err(PcztError::CombineConflict { .. })
        ),
        "a response that changes the transaction does not combine"
    );

    let mainnet_tagged = PcztBytes::from_serialized(second_signed.into_bytes(), Network::Mainnet);
    assert!(matches!(
        combiner.combine(vec![second.clone(), mainnet_tagged]),
        Err(PcztError::NetworkMismatch { .. })
    ));
    let malformed = PcztBytes::from_serialized(vec![0_u8; 32], network);
    assert!(matches!(
        combiner.combine(vec![second.clone(), malformed]),
        Err(PcztError::ParseFailed { .. })
    ));
    assert!(matches!(
        Redactor::new(Network::Mainnet).export_for_signer(&second),
        Err(PcztError::NetworkMismatch { .. })
    ));
    Ok(())
}
