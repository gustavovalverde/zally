//! A UFVK wallet that cannot prove a Sapling spend keeps the spend's inputs held for a trusted
//! prover, and releases them once the PCZT can never be mined.
//!
//! Until then, the inputs stay locked against other proposals for at least as long as the
//! PCZT can be mined, whether its expiry is the NU7 default or one the caller chose, and a
//! PCZT that never expires holds them until it is abandoned. A rebuild from the birthday
//! keeps each lock: the rescan finds the note reserved until the same height, and releasing
//! the PCZT leaves nothing for a later rebuild to restore.
//!
//! The UFVK wallet tracks the funded account of a seeded wallet on the same mock chain. Its
//! only note is the internal-scope Sapling note the seeded wallet shielded into, so a PCZT it
//! proposes needs that scope's proof-generation key. The seeded wallet stands in for the
//! trusted prover, and proves with the Sapling parameters its storage is configured with.
//!
//! A seeded wallet whose configured Sapling parameter file is missing or corrupt refuses to
//! prove its own Sapling spend with `PcztError::ProverUnavailable` and keeps the inputs held,
//! even when the platform-default location holds valid parameters. A PCZT whose Sapling proofs
//! are all present, or one that fails a check, loads no parameters and gets its usual answer.
//! A prover with its own Sapling loader awaits that loader, even when it yields first.

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};

use pczt::roles::{redactor::Redactor, verifier::Verifier};
use zally_chain::UnmineableReason;
use zally_core::{AccountId, BlockHeight, Network, PaymentRecipient};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions, SeedMaterial};
use zally_pczt::{PcztBytes, PcztError, Prover};
use zally_storage::{Sqlite, SqliteOptions};
use zally_testkit::TempWalletPath;
use zally_wallet::{ProposalPlan, Wallet, WalletError};
use zcash_keys::keys::UnifiedSpendingKey;

use super::reorg_fixtures::{
    ChainWallet, FixtureError, FundedChain, SAPLING_SPEND_TIP_HEIGHT, spendable_sapling_chain,
    sync_to_tip,
};

const PAYMENT_ZAT: u64 = 50_000;
/// A PCZT expiry close enough to the spend tip that the chain passes it while the
/// proposal's input locks are still in force.
const EXPIRY_HEIGHT: u32 = SAPLING_SPEND_TIP_HEIGHT + 10;
/// The height a PCZT proposed at the spend tip targets.
const TARGET_HEIGHT: u32 = SAPLING_SPEND_TIP_HEIGHT + 1;
/// The last height the proposal's 100-block input lock covers.
const PROPOSAL_LOCK_EXPIRY_HEIGHT: u32 = TARGET_HEIGHT + 100;
/// The expiry the ZIP 218 default delta of 120 blocks gives a PCZT targeting an NU7 height.
const NU7_DEFAULT_EXPIRY_HEIGHT: u32 = TARGET_HEIGHT + 120;
/// A caller-chosen expiry later than the NU7 default.
const LONG_EXPIRY_HEIGHT: u32 = TARGET_HEIGHT + 150;

/// A seed-free wallet tracking the funded account, synced to the funded wallet's tip.
struct UfvkWallet {
    _temp: TempWalletPath,
    wallet: Wallet,
    account_id: AccountId,
}

async fn ufvk_wallet(funded: &FundedChain) -> Result<UfvkWallet, TestError> {
    open_ufvk_wallet(
        funded,
        TempWalletPath::create().map_err(FixtureError::from)?,
    )
    .await
}

/// Opens, or reopens, the UFVK wallet stored at `temp` and syncs it to the tip.
async fn open_ufvk_wallet(
    funded: &FundedChain,
    temp: TempWalletPath,
) -> Result<UfvkWallet, TestError> {
    let base = &funded.base;
    let (wallet, account_id) = Wallet::ufvk_builder(
        base.network,
        base.wallet.export_ufvk(base.account_id).await?,
        Sqlite::new(SqliteOptions::for_network(base.network, temp.db_path())),
    )
    .open_or_create_account(base.chain.as_ref(), BlockHeight::from(1))
    .await?;
    sync_to_tip(&wallet, base.chain.as_ref()).await?;
    Ok(UfvkWallet {
        _temp: temp,
        wallet,
        account_id,
    })
}

/// Rebuilds the wallet from its birthday and rescans to the tip, checking that the rescan
/// finds the wallet's only note again, whether or not a PCZT holds it.
async fn rebuild_and_rescan(base: &ChainWallet, monitor: &UfvkWallet) -> Result<(), TestError> {
    monitor
        .wallet
        .reset_to_birthday(base.chain.as_ref())
        .await?;
    sync_to_tip(&monitor.wallet, base.chain.as_ref()).await?;
    assert_eq!(
        monitor
            .wallet
            .list_shielded_receives(monitor.account_id)
            .await?
            .len(),
        1,
        "the rescan finds the wallet's only note"
    );
    Ok(())
}

async fn self_payment(wallet: &Wallet, account_id: AccountId) -> Result<ProposalPlan, TestError> {
    let network = wallet.network();
    Ok(ProposalPlan::conventional(
        account_id,
        PaymentRecipient::UnifiedAddress {
            encoded: wallet
                .derive_next_address(account_id)
                .await?
                .encode(&network.to_parameters()),
            network,
        },
        zally_core::Zatoshis::try_from(PAYMENT_ZAT)
            .map_err(|_| TestError::Fixture("payment amount".to_owned()))?,
        None,
    ))
}

/// The scopes of the account's Sapling keys that received the notes `pczt` spends.
fn sapling_spend_scopes(
    pczt: &PcztBytes,
    network: Network,
    seed: &SeedMaterial,
) -> Result<Vec<Option<zip32::Scope>>, TestError> {
    let usk = UnifiedSpendingKey::from_seed(
        &network.to_parameters(),
        seed.expose_secret(),
        zip32::AccountId::ZERO,
    )
    .map_err(|err| TestError::Fixture(err.to_string()))?;
    let viewing_key = usk
        .sapling()
        .ok_or_else(|| TestError::Fixture("the account key lacks a pool".to_owned()))?
        .to_diversifiable_full_viewing_key();
    let mut scopes = Vec::new();
    Verifier::new(pczt.parse()?)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?
        .with_sapling::<Infallible, _>(|bundle| {
            scopes = bundle
                .spends()
                .iter()
                .map(|spend| {
                    let recipient = spend.recipient().as_ref()?;
                    [zip32::Scope::External, zip32::Scope::Internal]
                        .into_iter()
                        .find(|&scope| {
                            viewing_key
                                .to_ivk(scope)
                                .to_payment_address(*recipient.diversifier())
                                .as_ref()
                                == Some(recipient)
                        })
                })
                .collect();
            Ok(())
        })
        .map_err(|err| TestError::Fixture(format!("Sapling bundle did not parse: {err:?}")))?;
    Ok(scopes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ufvk_wallet_keeps_its_sapling_inputs_held_until_a_trusted_prover_proves_them()
-> Result<(), TestError> {
    let funded = spendable_sapling_chain().await?;
    let base = &funded.base;
    let network = base.network;
    let UfvkWallet {
        _temp,
        wallet,
        account_id,
    } = ufvk_wallet(&funded).await?;
    let payment = self_payment(&wallet, account_id).await?;
    let created = wallet.propose_pczt(payment.clone(), None).await?;
    assert_eq!(
        sapling_spend_scopes(&created, network, &base.seed)?,
        vec![Some(zip32::Scope::Internal)],
        "the PCZT spends the internal-scope note the seeded wallet shielded into"
    );

    for attempt in 0..2 {
        let refused = wallet.prove_pczt(&created).await;
        assert!(
            matches!(
                refused,
                Err(WalletError::SpendingKeyUnavailable {
                    operation: "prove_pczt"
                })
            ),
            "attempt {attempt}: {refused:?}"
        );
        assert!(
            wallet.propose_pczt(payment.clone(), None).await.is_err(),
            "attempt {attempt}: the refused PCZT keeps holding the wallet's only note"
        );
    }

    let proven = base.wallet.prove_pczt(&created).await?;
    assert!(
        Prover::new(network).prove(proven.clone()).await.is_ok(),
        "the seed's internal-scope key proves the spend the UFVK wallet could not"
    );
    wallet.prove_pczt(&proven).await?;
    assert!(
        wallet.propose_pczt(payment.clone(), None).await.is_err(),
        "proving elsewhere leaves the note held for the PCZT"
    );

    wallet.abandon_pczt(&created).await?;
    wallet.propose_pczt(payment, None).await?;
    Ok(())
}

/// Proves `pczt` with a Sapling loader that yields once and then resolves to no parameters.
async fn assert_prover_awaits_a_yielding_sapling_loader(base: &ChainWallet, pczt: &PcztBytes) {
    let has_loader_resumed = &AtomicBool::new(false);
    let unloaded = Prover::new(base.network)
        .with_sapling_prover(move || async move {
            tokio::task::yield_now().await;
            has_loader_resumed.store(true, Ordering::SeqCst);
            None
        })
        .prove_with_seed(pczt.clone(), &base.seed)
        .await;
    assert!(
        matches!(unloaded, Err(PcztError::ProverUnavailable)),
        "a loader that resolves to no parameters refuses the proof: {unloaded:?}"
    );
    assert!(
        has_loader_resumed.load(Ordering::SeqCst),
        "proving awaits a Sapling loader that yields before it resolves"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_refuses_to_prove_with_missing_or_corrupt_configured_sapling_parameters()
-> Result<(), TestError> {
    let funded = spendable_sapling_chain().await?;
    let base = &funded.base;
    let payment = self_payment(&base.wallet, base.account_id).await?;
    let created = base.wallet.propose_pczt(payment.clone(), None).await?;
    let proven = base.wallet.prove_pczt(&created).await?;
    assert_prover_awaits_a_yielding_sapling_loader(base, &created).await;
    let anchorless = PcztBytes::from_pczt(
        Redactor::new(created.parse()?)
            .map_err(|err| TestError::Fixture(format!("{err:?}")))?
            .redact_sapling_with(|mut sapling| sapling.clear_anchor())
            .finish(),
        base.network,
    )?;

    let FundedChain { base, .. } = funded;
    let ChainWallet {
        temp,
        wallet,
        storage,
        network,
        ..
    } = base;
    drop((wallet, storage));
    let spend_path = temp.dir().join(zcash_proofs::SAPLING_SPEND_NAME);
    let output_path = temp.dir().join(zcash_proofs::SAPLING_OUTPUT_NAME);
    let corrupt_output_path = temp.dir().join("corrupt-sapling-output.params");
    std::fs::write(&corrupt_output_path, b"not Sapling output parameters")
        .map_err(FixtureError::from)?;

    for (spend, output, label) in [
        (
            temp.dir().join("missing-sapling-spend.params"),
            output_path,
            "missing spend file",
        ),
        (spend_path, corrupt_output_path, "corrupt output file"),
    ] {
        let storage = Sqlite::new(
            SqliteOptions::for_network(network, temp.db_path())
                .with_sapling_proving_parameters(spend, output),
        );
        let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
        let (wallet, _) = Wallet::builder(network, sealing, storage).open().await?;

        let refused = wallet.prove_pczt(&created).await;
        assert!(
            matches!(
                refused,
                Err(WalletError::Pczt(PcztError::ProverUnavailable))
            ),
            "{label}: {refused:?}"
        );
        assert!(
            is_note_held(&wallet, &payment).await?,
            "{label}: the refused PCZT keeps holding the wallet's only note"
        );
        assert!(
            wallet.prove_pczt(&proven).await.is_ok(),
            "{label}: a PCZT whose Sapling proofs are all present loads no parameters"
        );
        let unprovable = wallet.prove_pczt(&anchorless).await;
        assert!(
            matches!(
                unprovable,
                Err(WalletError::Pczt(PcztError::UpstreamFailed { .. }))
            ),
            "{label}: a PCZT that fails a check is refused before parameters load: \
             {unprovable:?}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ufvk_wallet_releases_its_sapling_inputs_once_the_pczt_can_never_be_mined()
-> Result<(), TestError> {
    let funded = spendable_sapling_chain().await?;
    let base = &funded.base;
    let UfvkWallet {
        _temp,
        wallet,
        account_id,
    } = ufvk_wallet(&funded).await?;
    let payment = self_payment(&wallet, account_id).await?;
    let seeded_payment = self_payment(&base.wallet, base.account_id).await?;
    let expiry_height = BlockHeight::from(EXPIRY_HEIGHT);
    let created = wallet
        .propose_pczt(payment.clone(), Some(expiry_height))
        .await?;
    let seeded_created = base
        .wallet
        .propose_pczt(seeded_payment.clone(), Some(expiry_height))
        .await?;
    for pczt in [&created, &seeded_created] {
        assert_eq!(*pczt.parse()?.global().expiry_height(), EXPIRY_HEIGHT);
    }

    base.chain_handle.advance_tip(expiry_height);
    sync_to_tip(&wallet, base.chain.as_ref()).await?;
    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    assert!(
        wallet.propose_pczt(payment.clone(), None).await.is_err(),
        "the expired PCZT still holds the wallet's only note until a role judges it"
    );

    let expired = Some(UnmineableReason::Expired {
        expiry_height,
        next_height: BlockHeight::from(EXPIRY_HEIGHT + 1),
    });
    assert_eq!(
        unmineable_reason(&wallet.prove_pczt(&created).await),
        expired
    );
    assert_eq!(
        unmineable_reason(&base.wallet.prove_pczt(&seeded_created).await),
        expired,
        "the seeded wallet refuses its own expired PCZT the same way"
    );

    for (recreated, label) in [
        (wallet.propose_pczt(payment.clone(), None).await?, "UFVK"),
        (
            base.wallet.propose_pczt(seeded_payment, None).await?,
            "seeded",
        ),
    ] {
        assert!(
            *recreated.parse()?.global().expiry_height() > EXPIRY_HEIGHT,
            "the released {label} note funds a PCZT that expires later"
        );
    }

    assert_eq!(
        unmineable_reason(&wallet.prove_pczt(&created).await),
        expired
    );
    assert!(
        wallet.propose_pczt(payment, None).await.is_err(),
        "refusing the expired PCZT again leaves the recreated PCZT's note held"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pczt_keeps_its_inputs_locked_for_as_long_as_it_can_be_mined() -> Result<(), TestError> {
    let funded = spendable_sapling_chain().await?;
    let base = &funded.base;
    let default_expiry = pending_pczt(&funded, None, NU7_DEFAULT_EXPIRY_HEIGHT).await?;
    let long_expiry = pending_pczt(&funded, Some(LONG_EXPIRY_HEIGHT), LONG_EXPIRY_HEIGHT).await?;
    let short_expiry = pending_pczt(&funded, Some(EXPIRY_HEIGHT), EXPIRY_HEIGHT).await?;
    let wallets = [
        &default_expiry.ufvk.wallet,
        &long_expiry.ufvk.wallet,
        &short_expiry.ufvk.wallet,
    ];

    advance_to(base, &wallets, PROPOSAL_LOCK_EXPIRY_HEIGHT - 1).await?;
    assert!(
        short_expiry.is_note_held().await?,
        "a PCZT that expires inside the proposal's lock window keeps the whole window"
    );
    advance_to(base, &wallets, PROPOSAL_LOCK_EXPIRY_HEIGHT).await?;
    assert!(
        !short_expiry.is_note_held().await?,
        "the proposal's lock window ends on schedule for a PCZT that expired inside it"
    );
    for (pending, label) in [
        (&default_expiry, "NU7 default"),
        (&long_expiry, "caller-chosen"),
    ] {
        assert!(
            pending.is_note_held().await?,
            "a PCZT with a {label} expiry still holds its note after the proposal's lock window"
        );
    }

    advance_to(base, &wallets, NU7_DEFAULT_EXPIRY_HEIGHT - 1).await?;
    assert!(
        default_expiry.is_note_held().await?,
        "the default-expiry PCZT can still be mined in the next block"
    );
    advance_to(base, &wallets, NU7_DEFAULT_EXPIRY_HEIGHT).await?;
    assert!(
        !default_expiry.is_note_held().await?,
        "the default-expiry PCZT's note is released once no block can include the PCZT"
    );
    assert!(
        long_expiry.is_note_held().await?,
        "the caller-chosen expiry outlasts the default one"
    );

    advance_to(base, &wallets, LONG_EXPIRY_HEIGHT - 1).await?;
    assert!(
        long_expiry.is_note_held().await?,
        "the caller-chosen-expiry PCZT can still be mined in the next block"
    );
    advance_to(base, &wallets, LONG_EXPIRY_HEIGHT).await?;
    assert!(
        !long_expiry.is_note_held().await?,
        "the caller-chosen-expiry PCZT's note is released once no block can include the PCZT"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pczt_with_no_expiry_keeps_its_inputs_until_explicit_release() -> Result<(), TestError> {
    let funded = spendable_sapling_chain().await?;
    let monitor = ufvk_wallet(&funded).await?;
    let wallet = &monitor.wallet;
    let payment = self_payment(wallet, monitor.account_id).await?;
    let pczt = wallet
        .propose_pczt(payment.clone(), Some(BlockHeight::from(0)))
        .await?;
    assert_eq!(*pczt.parse()?.global().expiry_height(), 0);

    advance_to(&funded.base, &[wallet], LONG_EXPIRY_HEIGHT + 1).await?;
    assert!(is_note_held(wallet, &payment).await?);
    wallet.abandon_pczt(&pczt).await?;
    assert!(!is_note_held(wallet, &payment).await?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuilt_wallet_keeps_a_pczts_inputs_held_until_no_block_can_include_it()
-> Result<(), TestError> {
    let funded = spendable_sapling_chain().await?;
    let base = &funded.base;
    let pending = pending_pczt(&funded, None, NU7_DEFAULT_EXPIRY_HEIGHT).await?;

    rebuild_and_rescan(base, &pending.ufvk).await?;
    assert!(
        pending.is_note_held().await?,
        "the rescan finds the note still reserved for the pending PCZT"
    );

    let PendingPczt {
        ufvk,
        payment,
        pczt,
    } = pending;
    ufvk.wallet.reset_to_birthday(base.chain.as_ref()).await?;
    ufvk.wallet.reset_to_birthday(base.chain.as_ref()).await?;
    let UfvkWallet {
        _temp: temp,
        wallet,
        ..
    } = ufvk;
    drop(wallet);
    let pending = PendingPczt {
        ufvk: open_ufvk_wallet(&funded, temp).await?,
        payment,
        pczt,
    };
    assert!(
        pending.is_note_held().await?,
        "a rebuild before the rescan finds the note, and a reopen, keep the reservation"
    );

    advance_to(base, &[&pending.ufvk.wallet], NU7_DEFAULT_EXPIRY_HEIGHT - 1).await?;
    assert!(
        pending.is_note_held().await?,
        "the next block can still include the PCZT"
    );
    advance_to(base, &[&pending.ufvk.wallet], NU7_DEFAULT_EXPIRY_HEIGHT).await?;
    assert!(
        !pending.is_note_held().await?,
        "the reservation ends once no block can include the PCZT"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_keeps_each_pczt_lock_until_the_height_it_would_have_ended()
-> Result<(), TestError> {
    let funded = spendable_sapling_chain().await?;
    let base = &funded.base;
    let short_expiry = pending_pczt(&funded, Some(EXPIRY_HEIGHT), EXPIRY_HEIGHT).await?;
    let long_expiry = pending_pczt(&funded, Some(LONG_EXPIRY_HEIGHT), LONG_EXPIRY_HEIGHT).await?;
    let no_expiry = pending_pczt(&funded, Some(0), 0).await?;
    let wallets = [
        &short_expiry.ufvk.wallet,
        &long_expiry.ufvk.wallet,
        &no_expiry.ufvk.wallet,
    ];

    advance_to(base, &wallets, PROPOSAL_LOCK_EXPIRY_HEIGHT - 1).await?;
    for pending in [&short_expiry, &long_expiry, &no_expiry] {
        rebuild_and_rescan(base, &pending.ufvk).await?;
    }
    assert!(
        short_expiry.is_note_held().await?,
        "a PCZT that expired inside the proposal's lock window keeps the rest of the window"
    );
    advance_to(base, &wallets, PROPOSAL_LOCK_EXPIRY_HEIGHT).await?;
    assert!(
        !short_expiry.is_note_held().await?,
        "the proposal's lock window still ends on schedule"
    );

    advance_to(base, &wallets, LONG_EXPIRY_HEIGHT - 1).await?;
    for pending in [&long_expiry, &no_expiry] {
        rebuild_and_rescan(base, &pending.ufvk).await?;
    }
    assert!(
        long_expiry.is_note_held().await?,
        "the caller-chosen-expiry PCZT can still be mined in the next block"
    );
    advance_to(base, &wallets, LONG_EXPIRY_HEIGHT).await?;
    assert!(
        !long_expiry.is_note_held().await?,
        "the caller-chosen expiry still ends the reservation"
    );
    assert!(
        no_expiry.is_note_held().await?,
        "a PCZT that never expires keeps its note across rebuilds"
    );

    no_expiry.ufvk.wallet.abandon_pczt(&no_expiry.pczt).await?;
    assert!(!no_expiry.is_note_held().await?);
    rebuild_and_rescan(base, &no_expiry.ufvk).await?;
    assert!(
        !no_expiry.is_note_held().await?,
        "an abandoned PCZT leaves no reservation for a later rebuild to restore"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_restores_only_the_lock_of_the_pczt_that_selected_the_note_last()
-> Result<(), TestError> {
    let funded = spendable_sapling_chain().await?;
    let base = &funded.base;
    let monitor = ufvk_wallet(&funded).await?;
    let wallet = &monitor.wallet;
    let payment = self_payment(wallet, monitor.account_id).await?;
    let superseded = wallet
        .propose_pczt(payment.clone(), Some(BlockHeight::from(EXPIRY_HEIGHT)))
        .await?;
    advance_to(base, &[wallet], PROPOSAL_LOCK_EXPIRY_HEIGHT).await?;
    let holder = wallet.propose_pczt(payment.clone(), None).await?;

    rebuild_and_rescan(base, &monitor).await?;
    assert!(
        is_note_held(wallet, &payment).await?,
        "the note stays reserved for the PCZT that selected it after the first lock ended"
    );
    wallet.abandon_pczt(&superseded).await?;
    assert!(
        is_note_held(wallet, &payment).await?,
        "abandoning the superseded PCZT leaves the holder's reservation in place"
    );
    wallet.abandon_pczt(&holder).await?;
    assert!(!is_note_held(wallet, &payment).await?);
    rebuild_and_rescan(base, &monitor).await?;
    assert!(
        !is_note_held(wallet, &payment).await?,
        "a released note stays free after a later rebuild"
    );
    Ok(())
}

/// A UFVK wallet whose only note funds a PCZT, the payment that PCZT makes, and the PCZT.
struct PendingPczt {
    ufvk: UfvkWallet,
    payment: ProposalPlan,
    pczt: PcztBytes,
}

impl PendingPczt {
    async fn is_note_held(&self) -> Result<bool, TestError> {
        is_note_held(&self.ufvk.wallet, &self.payment).await
    }
}

/// Opens a UFVK wallet and proposes a PCZT for `target_expiry_height`, checking that the
/// PCZT expires at `expiry_height`.
async fn pending_pczt(
    funded: &FundedChain,
    target_expiry_height: Option<u32>,
    expiry_height: u32,
) -> Result<PendingPczt, TestError> {
    let ufvk = ufvk_wallet(funded).await?;
    let payment = self_payment(&ufvk.wallet, ufvk.account_id).await?;
    let pczt = ufvk
        .wallet
        .propose_pczt(payment.clone(), target_expiry_height.map(BlockHeight::from))
        .await?;
    assert_eq!(*pczt.parse()?.global().expiry_height(), expiry_height);
    Ok(PendingPczt {
        ufvk,
        payment,
        pczt,
    })
}

/// Advances the mock chain to `tip_height` and syncs every wallet to it.
async fn advance_to(
    base: &ChainWallet,
    wallets: &[&Wallet],
    tip_height: u32,
) -> Result<(), TestError> {
    base.chain_handle.advance_tip(BlockHeight::from(tip_height));
    for wallet in wallets {
        sync_to_tip(wallet, base.chain.as_ref()).await?;
    }
    Ok(())
}

async fn is_note_held(wallet: &Wallet, payment: &ProposalPlan) -> Result<bool, TestError> {
    match wallet.propose_pczt(payment.clone(), None).await {
        Ok(competing) => {
            wallet.abandon_pczt(&competing).await?;
            Ok(false)
        }
        Err(WalletError::InsufficientBalance { .. }) => Ok(true),
        Err(other) => Err(other.into()),
    }
}

fn unmineable_reason<T>(outcome: &Result<T, WalletError>) -> Option<UnmineableReason> {
    match outcome {
        Err(WalletError::TransactionUnmineable { reason }) => Some(*reason),
        _ => None,
    }
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("fixture error: {0}")]
    Setup(#[from] FixtureError),
    #[error("PCZT error: {0}")]
    Pczt(#[from] PcztError),
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
    #[error("fixture error: {0}")]
    Fixture(String),
}
