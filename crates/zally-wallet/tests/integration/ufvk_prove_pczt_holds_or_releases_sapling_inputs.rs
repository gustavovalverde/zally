//! A UFVK wallet that cannot prove a Sapling spend keeps the spend's inputs held for a trusted
//! prover, and releases them once the PCZT can never be mined.
//!
//! Until then, the inputs stay locked against other proposals for at least as long as the
//! PCZT can be mined, whether its expiry is the NU7 default or one the caller chose, and a
//! PCZT that would never expire is refused.
//!
//! The UFVK wallet tracks the funded account of a seeded wallet on the same mock chain. Its
//! only note is the internal-scope Sapling note the seeded wallet shielded into, so a PCZT it
//! proposes needs that scope's proof-generation key. The seeded wallet stands in for the
//! trusted prover. Sapling proof creation needs the proving parameters in the
//! platform-default location; without them, the seeded proof stops at
//! `PcztError::ProverUnavailable`.

use std::convert::Infallible;

use pczt::roles::verifier::Verifier;
use zally_chain::UnmineableReason;
use zally_core::{AccountId, BlockHeight, Network, PaymentRecipient};
use zally_keys::SeedMaterial;
use zally_pczt::{PcztBytes, PcztError, Prover};
use zally_storage::{ProposalRejectionKind, Sqlite, SqliteOptions};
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
    let base = &funded.base;
    let temp = TempWalletPath::create().map_err(FixtureError::from)?;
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
    let viewing_key = usk.sapling().to_diversifiable_full_viewing_key();
    let mut scopes = Vec::new();
    Verifier::new(pczt.parse()?)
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

    let proven = match base.wallet.prove_pczt(&created).await {
        Ok(proven) => proven,
        Err(WalletError::Pczt(PcztError::ProverUnavailable)) => {
            wallet.abandon_pczt(&created).await?;
            wallet.propose_pczt(payment, None).await?;
            return Ok(());
        }
        Err(other) => return Err(other.into()),
    };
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
        short_expiry.holds_its_note().await?,
        "a PCZT that expires inside the proposal's lock window keeps the whole window"
    );
    advance_to(base, &wallets, PROPOSAL_LOCK_EXPIRY_HEIGHT).await?;
    assert!(
        !short_expiry.holds_its_note().await?,
        "the proposal's lock window ends on schedule for a PCZT that expired inside it"
    );
    for (pending, label) in [
        (&default_expiry, "NU7 default"),
        (&long_expiry, "caller-chosen"),
    ] {
        assert!(
            pending.holds_its_note().await?,
            "a PCZT with a {label} expiry still holds its note after the proposal's lock window"
        );
    }

    advance_to(base, &wallets, NU7_DEFAULT_EXPIRY_HEIGHT - 1).await?;
    assert!(
        default_expiry.holds_its_note().await?,
        "the default-expiry PCZT can still be mined in the next block"
    );
    advance_to(base, &wallets, NU7_DEFAULT_EXPIRY_HEIGHT).await?;
    assert!(
        !default_expiry.holds_its_note().await?,
        "the default-expiry PCZT's note is released once no block can include the PCZT"
    );
    assert!(
        long_expiry.holds_its_note().await?,
        "the caller-chosen expiry outlasts the default one"
    );

    advance_to(base, &wallets, LONG_EXPIRY_HEIGHT - 1).await?;
    assert!(
        long_expiry.holds_its_note().await?,
        "the caller-chosen-expiry PCZT can still be mined in the next block"
    );
    advance_to(base, &wallets, LONG_EXPIRY_HEIGHT).await?;
    assert!(
        !long_expiry.holds_its_note().await?,
        "the caller-chosen-expiry PCZT's note is released once no block can include the PCZT"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pczt_that_would_never_expire_is_refused_without_holding_its_inputs()
-> Result<(), TestError> {
    let funded = spendable_sapling_chain().await?;
    let UfvkWallet {
        _temp,
        wallet,
        account_id,
    } = ufvk_wallet(&funded).await?;
    let payment = self_payment(&wallet, account_id).await?;

    let refused = wallet
        .propose_pczt(payment.clone(), Some(BlockHeight::from(0)))
        .await;
    assert!(
        matches!(
            refused,
            Err(WalletError::ProposalRejected {
                kind: ProposalRejectionKind::Other,
                ..
            })
        ),
        "{refused:?}"
    );
    assert!(
        !holds_its_note(&wallet, &payment).await?,
        "the refused PCZT leaves the wallet's only note selectable"
    );
    Ok(())
}

/// A UFVK wallet whose only note funds a PCZT, and the payment that PCZT makes.
struct PendingPczt {
    ufvk: UfvkWallet,
    payment: ProposalPlan,
}

impl PendingPczt {
    async fn holds_its_note(&self) -> Result<bool, TestError> {
        holds_its_note(&self.ufvk.wallet, &self.payment).await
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
    Ok(PendingPczt { ufvk, payment })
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

/// Whether a PCZT holds the wallet's only note, judged by proposing the same payment again.
///
/// A proposal that succeeds locks the note itself, so a wallet that reports `false` holds the
/// note for the new PCZT afterward.
async fn holds_its_note(wallet: &Wallet, payment: &ProposalPlan) -> Result<bool, TestError> {
    match wallet.propose_pczt(payment.clone(), None).await {
        Ok(_) => Ok(false),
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
